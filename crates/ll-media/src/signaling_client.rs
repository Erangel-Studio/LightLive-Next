//! Real-wire WebSocket signaling client & `MediaEngine` SDP/ICE driver.
//!
//! Extracted from the verified `ll-e2e-smoke` real-wire loop so the Tauri desktop shell
//! (`apps/desktop/src-tauri`) connects directly to the Cloudflare Workers + Durable Object
//! signaling service (`DEFAULT_SIGNALING_BASE_URL`), fetches short-lived Cloudflare Calls
//! TURN credentials, reconciles Full-Mesh peers, and pumps `dtlsProof`-authenticated SDP/ICE.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use libwebrtc::peer_connection_factory::IceServer;
use ll_proto::{
    ErrorCode, LlError, MediaEnginePort, PeerCapabilities, PeerId, Platform, RoomCoordSnapshot,
    WsEnvelope,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Mutex};
use tokio_tungstenite::tungstenite::{
    protocol::{frame::coding::CloseCode, CloseFrame},
    Message,
};
use tracing::{debug, warn};
use zeroize::Zeroizing;

use crate::engine::MediaEngine;
use crate::peer::{IceCandidatePayload, OutboundSignal, RoomMediaAuth};
use crate::video::is_polite_peer;

/// Default production Cloudflare Workers signaling endpoint.
pub const DEFAULT_SIGNALING_BASE_URL: &str = "https://lightlive-signaling.528500308.workers.dev";

/// Plain-text `"ping"` heartbeat interval handled at the edge by Cloudflare DO Hibernation
/// (`WebSocketRequestResponsePair("ping", "pong")`) without waking the Durable Object.
pub const SIGNALING_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

/// Maximum wait for WebSocket handshake & initial `welcome` response.
pub const SIGNALING_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ENTRY_APPROVAL_TIMEOUT: Duration = Duration::from_secs(65);

/// Parameters required to join a room over the real WebSocket signaling server.
#[derive(Clone)]
pub struct SignalingConnectParams {
    pub base_url: String,
    pub room_id: String,
    pub room_auth_key: Arc<Zeroizing<[u8; 32]>>,
    pub nickname: String,
    pub platform: Platform,
    pub capabilities: PeerCapabilities,
    pub invite_code: Option<String>,
}

/// Inbound signaling events forwarded from the background WebSocket loop to the host app.
#[derive(Debug, Clone)]
pub enum SignalingEvent {
    StateSync {
        snapshot: Box<RoomCoordSnapshot>,
        reason: String,
    },
    ServerError(LlError),
    InviteState(Value),
    EntryWaiting(Value),
    EntryRequest(Value),
    EntryRejected(Value),
    EntryResolved(Value),
    Disconnected {
        reason: String,
    },
}

/// Application close codes distinguish deliberate room leave from recoverable
/// transport loss. A handle drop is reconnectable; an explicit leave wins over
/// a pending transient close and is never downgraded by Drop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CloseIntent {
    Running,
    Reconnect,
    Leave,
}

impl CloseIntent {
    fn frame(self) -> CloseFrame {
        let (code, reason) = match self {
            Self::Leave => (4000, "Room left"),
            Self::Running | Self::Reconnect => (4006, "Reconnect"),
        };
        CloseFrame {
            code: CloseCode::from(code),
            reason: reason.into(),
        }
    }
}

fn request_close(tx: &watch::Sender<CloseIntent>, requested: CloseIntent) {
    tx.send_if_modified(|intent| {
        if *intent == CloseIntent::Leave || *intent == requested {
            return false;
        }
        *intent = requested;
        true
    });
}

/// Active signaling connection handle stored by the desktop runtime.
pub struct SignalingHandle {
    pub self_peer_id: PeerId,
    pub resume_token: String,
    pub initial_snapshot: RoomCoordSnapshot,
    outbound_tx: mpsc::UnboundedSender<String>,
    cancel_tx: watch::Sender<CloseIntent>,
}

impl SignalingHandle {
    /// Enqueues a `WsEnvelope` JSON text message for transmission over the active WebSocket.
    pub fn send_envelope(&self, msg_type: &str, payload: Value) -> Result<(), LlError> {
        let env = WsEnvelope {
            v: 1,
            msg_type: msg_type.to_owned(),
            req_id: None,
            state_epoch: None,
            payload,
        };
        let encoded = serde_json::to_string(&env).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("serialize ws envelope: {e}"))
        })?;
        self.outbound_tx.send(encoded).map_err(|_| {
            LlError::with_detail(ErrorCode::SignalingTimeout, "signaling channel closed")
        })
    }

    /// Stops the driver while allowing short-lived same-room resume.
    pub fn close(&self) {
        request_close(&self.cancel_tx, CloseIntent::Reconnect);
    }

    /// Deliberate user room exit. Tell the server to revoke this membership
    /// immediately rather than reserving it for a reconnection grace period.
    pub fn leave(&self) {
        request_close(&self.cancel_tx, CloseIntent::Leave);
    }
}

impl Drop for SignalingHandle {
    fn drop(&mut self) {
        self.close();
    }
}

/// Normalizes a signaling base URL (`https://`, `http://`, `wss://`, `ws://`) to HTTP(S).
pub fn normalize_http_base_url(base_url: &str) -> Result<String, LlError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("wss://") {
        Ok(format!("https://{rest}"))
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        Ok(format!("http://{rest}"))
    } else if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Ok(trimmed.to_owned())
    } else {
        Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!("invalid signaling base URL: {base_url}"),
        ))
    }
}

/// Converts a signaling base URL + derived 43-char `room_id` into `/v1/rooms/{room_id}/ws`.
pub fn build_room_ws_url(base_url: &str, room_id: &str) -> Result<String, LlError> {
    let http_base = normalize_http_base_url(base_url)?;
    let ws_base = if let Some(rest) = http_base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!("unsupported signaling scheme: {base_url}"),
        ));
    };
    Ok(format!("{ws_base}/v1/rooms/{room_id}/ws"))
}

/// Parses `/v1/turn-credentials` JSON response into `libwebrtc::IceServer` entries and expiry.
pub fn parse_turn_credentials_json(val: &Value) -> (Vec<IceServer>, u64) {
    let expires_at_ms = val.get("expiresAtMs").and_then(Value::as_u64).unwrap_or(0);
    let mut servers = Vec::new();
    if let Some(arr) = val.get("iceServers").and_then(Value::as_array) {
        for item in arr {
            let urls: Vec<String> = match item.get("urls") {
                Some(Value::String(s)) if !s.trim().is_empty() => vec![s.clone()],
                Some(Value::Array(list)) => list
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .collect(),
                _ => Vec::new(),
            };
            if urls.is_empty() {
                continue;
            }
            let username = item
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let password = item
                .get("credential")
                .or_else(|| item.get("password"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            servers.push(IceServer {
                urls,
                username,
                password,
            });
        }
    }
    (servers, expires_at_ms)
}

/// Fetches short-lived STUN/TURN credentials from `POST {base_url}/v1/turn-credentials`.
pub async fn fetch_turn_credentials(
    base_url: &str,
    room_id: &str,
    peer_id: &str,
    resume_token: &str,
) -> Result<(Vec<IceServer>, u64), LlError> {
    let http_base = normalize_http_base_url(base_url)?;
    let url = format!("{http_base}/v1/turn-credentials");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("http client: {e}")))?;

    let resp = client
        .post(&url)
        .bearer_auth(resume_token)
        .json(&json!({ "roomId": room_id, "peerId": peer_id }))
        .send()
        .await
        .map_err(|e| {
            LlError::with_detail(ErrorCode::SignalingTimeout, format!("turn fetch: {e}"))
        })?;

    if !resp.status().is_success() {
        return Err(LlError::with_detail(
            ErrorCode::SignalingTimeout,
            format!("turn endpoint returned HTTP {}", resp.status()),
        ));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("parse turn json: {e}")))?;
    Ok(parse_turn_credentials_json(&body))
}

fn serialize_outbound_signal(sig: OutboundSignal) -> Result<String, LlError> {
    let payload = match sig {
        OutboundSignal::Sdp {
            to_peer_id,
            media_epoch,
            sdp_type,
            sdp,
            dtls_proof,
        } => json!({
            "toPeerId": to_peer_id,
            "mediaEpoch": media_epoch,
            "kind": sdp_type,
            "data": { "sdp": sdp },
            "dtlsProof": dtls_proof,
        }),
        OutboundSignal::IceCandidate {
            to_peer_id,
            media_epoch,
            candidate,
        } => json!({
            "toPeerId": to_peer_id,
            "mediaEpoch": media_epoch,
            "kind": "ice",
            "data": {
                "sdpMid": candidate.sdp_mid,
                "sdpMlineIndex": candidate.sdp_mline_index,
                "candidate": candidate.candidate,
            },
        }),
    };
    let env = WsEnvelope {
        v: 1,
        msg_type: "rtc_signal".to_owned(),
        req_id: None,
        state_epoch: None,
        payload,
    };
    serde_json::to_string(&env).map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("serialize rtc_signal: {e}"))
    })
}

fn parse_server_error(payload: &Value) -> LlError {
    let code: ErrorCode = payload
        .get("code")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(ErrorCode::InvalidState);
    if let Some(detail) = payload.get("detail").and_then(Value::as_str) {
        LlError::with_detail(code, detail.to_owned())
    } else {
        LlError::new(code)
    }
}

async fn apply_inbound_rtc_signal(
    media: &MediaEngine,
    self_peer_id: &str,
    connected_peers: &mut HashSet<PeerId>,
    authoritative_peers: &HashSet<PeerId>,
    payload: &Value,
) {
    let Some(from) = payload.get("fromPeerId").and_then(Value::as_str) else {
        return;
    };
    let from_id = from.to_owned();
    // RTC signals are not membership authority.  A delayed signal from a
    // departed peer must not trigger lazy connect and recreate a PeerSession
    // after reconcile_mesh_peers removed it from the authoritative snapshot.
    if !is_authoritative_peer(authoritative_peers, &from_id) {
        debug!(peer = %from_id, "ignoring RTC signal from non-member peer");
        return;
    }
    if !connected_peers.contains(&from_id) {
        let polite = is_polite_peer(self_peer_id, &from_id);
        if let Err(err) = media.connect_peer(&from_id, polite).await {
            warn!(peer = %from_id, error = ?err, "failed to lazily connect peer on rtc_signal");
            return;
        }
        connected_peers.insert(from_id.clone());
    }

    let media_epoch = payload
        .get("mediaEpoch")
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "offer" | "answer" => {
            if let Some(sdp) = payload
                .get("data")
                .and_then(|d| d.get("sdp"))
                .and_then(Value::as_str)
            {
                let proof = payload.get("dtlsProof").and_then(Value::as_str);
                if let Err(err) = media
                    .handle_remote_sdp(&from_id, media_epoch, kind, sdp, proof)
                    .await
                {
                    warn!(peer = %from_id, kind, error = ?err, "handle_remote_sdp failed");
                }
            }
        }
        "ice" => {
            if let Some(data) = payload.get("data") {
                let cand = IceCandidatePayload {
                    sdp_mid: data
                        .get("sdpMid")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    sdp_mline_index: data
                        .get("sdpMlineIndex")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32,
                    candidate: data
                        .get("candidate")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
                if let Err(err) = media.add_remote_ice_candidate(&from_id, cand).await {
                    debug!(peer = %from_id, error = ?err, "add_remote_ice_candidate ignored");
                }
            }
        }
        _ => {}
    }
}

#[inline]
fn is_authoritative_peer(authoritative_peers: &HashSet<PeerId>, peer_id: &str) -> bool {
    authoritative_peers.contains(peer_id)
}

async fn reconcile_mesh_peers(
    media: &MediaEngine,
    self_peer_id: &str,
    connected_peers: &mut HashSet<PeerId>,
    snapshot: &RoomCoordSnapshot,
) {
    media.set_share_owner(
        snapshot.share.share_epoch,
        snapshot.share.sharer_peer_id.as_ref(),
    );

    let desired: HashSet<PeerId> = snapshot
        .peers
        .iter()
        .filter(|p| p.peer_id != self_peer_id)
        .map(|p| p.peer_id.clone())
        .collect();

    let departed: Vec<PeerId> = connected_peers.difference(&desired).cloned().collect();
    for peer_id in departed {
        let _ = media.disconnect_peer(&peer_id).await;
        connected_peers.remove(&peer_id);
    }

    let joined: Vec<PeerId> = desired.difference(connected_peers).cloned().collect();
    for peer_id in joined {
        let polite = is_polite_peer(self_peer_id, &peer_id);
        match media.connect_peer(&peer_id, polite).await {
            Ok(()) => {
                connected_peers.insert(peer_id);
            }
            Err(err) => {
                warn!(peer = %peer_id, error = ?err, "failed to connect newly joined peer");
            }
        }
    }
}

/// Connects to the Cloudflare Workers signaling Durable Object, performs `hello` -> `welcome`,
/// initializes Full-Mesh WebRTC peer connections on `media`, and spawns the background pump
/// forwarding SDP/ICE, heartbeats, and room state transitions.
pub async fn connect_and_drive_signaling(
    params: SignalingConnectParams,
    media: Arc<MediaEngine>,
    outbound_sig_rx: Arc<Mutex<mpsc::UnboundedReceiver<OutboundSignal>>>,
    event_tx: mpsc::UnboundedSender<SignalingEvent>,
) -> Result<SignalingHandle, LlError> {
    connect_and_drive_signaling_with_resume(params, media, outbound_sig_rx, event_tx, None).await
}

pub async fn connect_and_drive_signaling_with_resume(
    params: SignalingConnectParams,
    media: Arc<MediaEngine>,
    outbound_sig_rx: Arc<Mutex<mpsc::UnboundedReceiver<OutboundSignal>>>,
    event_tx: mpsc::UnboundedSender<SignalingEvent>,
    resume: Option<(&str, &str)>,
) -> Result<SignalingHandle, LlError> {
    // 2. Connect WebSocket to `/v1/rooms/{room_id}/ws`
    let ws_url = build_room_ws_url(&params.base_url, &params.room_id)?;
    let (mut ws, _) = tokio::time::timeout(
        SIGNALING_CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(&ws_url),
    )
    .await
    .map_err(|_| LlError::with_detail(ErrorCode::SignalingTimeout, "websocket connect timeout"))?
    .map_err(|e| {
        LlError::with_detail(
            ErrorCode::SignalingTimeout,
            format!("websocket connect failed: {e}"),
        )
    })?;

    // 3. Send `hello` envelope
    let mut hello_payload = json!({
        "nickname": params.nickname,
        "platform": params.platform,
        "capabilities": params.capabilities,
    });
    if let Some(code) = params
        .invite_code
        .as_deref()
        .filter(|c| !c.trim().is_empty())
    {
        hello_payload["inviteCode"] = json!(code.trim());
    }
    if let Some((peer_id, token)) = resume {
        hello_payload["resumePeerId"] = json!(peer_id);
        hello_payload["resumeToken"] = json!(token);
    }
    let hello_env = WsEnvelope {
        v: 1,
        msg_type: "hello".to_owned(),
        req_id: None,
        state_epoch: None,
        payload: hello_payload,
    };
    let hello_txt = serde_json::to_string(&hello_env)
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("serialize hello: {e}")))?;
    ws.send(Message::Text(hello_txt.into()))
        .await
        .map_err(|e| {
            LlError::with_detail(ErrorCode::SignalingTimeout, format!("send hello: {e}"))
        })?;

    // 4. Wait for authoritative `welcome` (or server `error` such as `LL_E_ROOM_FULL`)
    let welcome_env = async {
        let mut deadline = tokio::time::Instant::now() + SIGNALING_CONNECT_TIMEOUT;
        let mut waiting = false;
        while let Some(frame) = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| LlError::with_detail(ErrorCode::SignalingTimeout, "welcome timeout"))?
        {
            let msg = frame.map_err(|e| {
                LlError::with_detail(ErrorCode::SignalingTimeout, format!("ws read: {e}"))
            })?;
            match msg {
                Message::Text(txt) => {
                    if txt == "pong" {
                        continue;
                    }
                    let env: WsEnvelope<Value> = serde_json::from_str(&txt).map_err(|e| {
                        LlError::with_detail(
                            ErrorCode::Internal,
                            format!("parse signaling envelope: {e}"),
                        )
                    })?;
                    match env.msg_type.as_str() {
                        "welcome" => return Ok(env),
                        "error" => return Err(parse_server_error(&env.payload)),
                        "entry_waiting" => {
                            if !waiting {
                                deadline = tokio::time::Instant::now() + ENTRY_APPROVAL_TIMEOUT;
                                waiting = true;
                            }
                            let _ = event_tx.send(SignalingEvent::EntryWaiting(env.payload));
                        }
                        "entry_rejected" => {
                            let reason = env
                                .payload
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or("entry rejected")
                                .to_owned();
                            let _ = event_tx.send(SignalingEvent::EntryRejected(env.payload));
                            return Err(LlError::with_detail(ErrorCode::InvalidState, reason));
                        }
                        _ => {}
                    }
                }
                Message::Ping(p) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Message::Close(_) => {
                    return Err(LlError::with_detail(
                        ErrorCode::SignalingTimeout,
                        "signaling closed before welcome",
                    ));
                }
                _ => {}
            }
        }
        Err(LlError::with_detail(
            ErrorCode::SignalingTimeout,
            "signaling stream ended before welcome",
        ))
    }
    .await?;

    let self_peer_id = welcome_env
        .payload
        .get("selfPeerId")
        .and_then(Value::as_str)
        .ok_or_else(|| LlError::with_detail(ErrorCode::Internal, "welcome missing selfPeerId"))?
        .to_owned();
    let resume_token = welcome_env
        .payload
        .get("resumeToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            LlError::with_detail(ErrorCode::InvalidState, "welcome missing resumeToken")
        })?
        .to_owned();
    // Hold the receiver ownership across setup and pump, serializing teardown of the old
    // connection with new room media configuration.
    let mut sig_rx = Arc::clone(&outbound_sig_rx).lock_owned().await;
    // TURN credentials are authorized only after authoritative welcome. Discard old room
    // credentials on failure so a previous session is never silently reused.
    match fetch_turn_credentials(
        &params.base_url,
        &params.room_id,
        &self_peer_id,
        &resume_token,
    )
    .await
    {
        Ok((servers, expires)) if !servers.is_empty() => {
            media.update_turn_credentials(servers, expires).await
        }
        _ => {
            media.update_turn_credentials(Vec::new(), 0).await;
            let _ = event_tx.send(SignalingEvent::ServerError(LlError::with_detail(
                ErrorCode::SignalingTimeout,
                "TURN unavailable; attempting direct ICE",
            )));
        }
    }
    let initial_snapshot: RoomCoordSnapshot = serde_json::from_value(
        welcome_env
            .payload
            .get("snapshot")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("parse welcome snapshot: {e}"))
    })?;

    // 5. Configure room media auth and clear any stale outbound signals from a prior session
    media.set_room_auth(Some(RoomMediaAuth {
        room_id: params.room_id.clone(),
        self_peer_id: self_peer_id.clone(),
        room_auth_key: params.room_auth_key,
    }));
    while sig_rx.try_recv().is_ok() {}

    // 6. Connect WebRTC peers already in the room
    let mut connected_peers = HashSet::new();
    let mut authoritative_peers: HashSet<PeerId> = initial_snapshot
        .peers
        .iter()
        .filter(|peer| peer.peer_id != self_peer_id)
        .map(|peer| peer.peer_id.clone())
        .collect();
    reconcile_mesh_peers(
        &media,
        &self_peer_id,
        &mut connected_peers,
        &initial_snapshot,
    )
    .await;

    // 7. Spawn background WebSocket + MediaEngine signal pump
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
    let (cancel_tx, mut cancel_rx) = watch::channel(CloseIntent::Running);

    let driver_self_id = self_peer_id.clone();
    let driver_token = resume_token.clone();
    let driver_base = params.base_url.clone();
    let driver_room = params.room_id.clone();
    let driver_media = Arc::clone(&media);
    tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(SIGNALING_HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip immediate tick at t=0
        heartbeat.tick().await;

        loop {
            tokio::select! {
                _ = cancel_rx.changed() => {
                    // Copy the intent out of the watch lock before the socket await.
                    // If the last handle disappeared without a value, treat as reconnect.
                    let intent = *cancel_rx.borrow_and_update();
                    let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(Some(intent.frame()))).await;
                    break;
                }
                Some(txt) = outbound_rx.recv() => {
                    if let Err(err) = ws.send(Message::Text(txt.into())).await {
                        let _ = event_tx.send(SignalingEvent::Disconnected {
                            reason: format!("ws send failed: {err}"),
                        });
                        break;
                    }
                }
                Some(sig) = sig_rx.recv() => {
                    match serialize_outbound_signal(sig) {
                        Ok(txt) => {
                            if let Err(err) = ws.send(Message::Text(txt.into())).await {
                                let _ = event_tx.send(SignalingEvent::Disconnected {
                                    reason: format!("ws rtc_signal send failed: {err}"),
                                });
                                break;
                            }
                        }
                        Err(err) => {
                            warn!(error = ?err, "failed to serialize outbound rtc_signal");
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    if driver_media.needs_turn_refresh(crate::peer::now_unix_ms()) {
                        match fetch_turn_credentials(&driver_base, &driver_room, &driver_self_id, &driver_token).await {
                            Ok((servers, expires)) if !servers.is_empty() => driver_media.update_turn_credentials(servers, expires).await,
                            _ => {
                                let _ = event_tx.send(SignalingEvent::ServerError(LlError::with_detail(ErrorCode::SignalingTimeout, "TURN credential refresh failed")));
                            }
                        }
                    }
                    if let Err(err) = ws.send(Message::Text("ping".into())).await {
                        let _ = event_tx.send(SignalingEvent::Disconnected {
                            reason: format!("ws heartbeat failed: {err}"),
                        });
                        break;
                    }
                }
                frame = ws.next() => {
                    match frame {
                        Some(Ok(Message::Text(txt))) => {
                            if txt == "pong" {
                                continue;
                            }
                            let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) else {
                                continue;
                            };
                            match env.msg_type.as_str() {
                                "rtc_signal" => {
                                    apply_inbound_rtc_signal(
                                        &driver_media,
                                        &driver_self_id,
                                        &mut connected_peers,
                                        &authoritative_peers,
                                        &env.payload,
                                    )
                                    .await;
                                }
                                "state_sync" => {
                                    if let Some(snap_val) = env.payload.get("snapshot") {
                                        if let Ok(snapshot) = serde_json::from_value::<RoomCoordSnapshot>(snap_val.clone()) {
                                            let reason = env
                                                .payload
                                                .get("reason")
                                                .and_then(Value::as_str)
                                                .unwrap_or("sync")
                                                .to_owned();
                                            authoritative_peers = snapshot
                                                .peers
                                                .iter()
                                                .filter(|peer| peer.peer_id != driver_self_id)
                                                .map(|peer| peer.peer_id.clone())
                                                .collect();
                                            reconcile_mesh_peers(
                                                &driver_media,
                                                &driver_self_id,
                                                &mut connected_peers,
                                                &snapshot,
                                            )
                                            .await;
                                            let _ = event_tx.send(SignalingEvent::StateSync {
                                                snapshot: Box::new(snapshot),
                                                reason,
                                            });
                                        }
                                    }
                                }
                                "error" => {
                                    let _ = event_tx.send(SignalingEvent::ServerError(
                                        parse_server_error(&env.payload),
                                    ));
                                }
                                "invite_state" => {
                                    let _ = event_tx.send(SignalingEvent::InviteState(env.payload));
                                }
                                "entry_waiting" => {
                                    let _ = event_tx.send(SignalingEvent::EntryWaiting(env.payload));
                                }
                                "entry_request" => {
                                    let _ = event_tx.send(SignalingEvent::EntryRequest(env.payload));
                                }
                                "entry_rejected" => {
                                    let _ = event_tx.send(SignalingEvent::EntryRejected(env.payload));
                                }
                                "entry_resolved" => {
                                    let _ = event_tx.send(SignalingEvent::EntryResolved(env.payload));
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let reason = frame
                                .map(|f| format!("closed ({}): {}", f.code, f.reason))
                                .unwrap_or_else(|| "closed by remote".to_owned());
                            let _ = event_tx.send(SignalingEvent::Disconnected { reason });
                            break;
                        }
                        Some(Err(err)) => {
                            let _ = event_tx.send(SignalingEvent::Disconnected {
                                reason: format!("ws error: {err}"),
                            });
                            break;
                        }
                        None => {
                            let _ = event_tx.send(SignalingEvent::Disconnected {
                                reason: "ws stream closed".to_owned(),
                            });
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        // Stop transport and drop stale peer sessions before another driver can acquire
        // the outbound receiver. Never leave old screen senders alive across disconnect.
        driver_media.set_share_owner(0, None);
        for peer_id in connected_peers {
            let _ = driver_media.disconnect_peer(&peer_id).await;
        }
        let _ = driver_media.stop_screen_video().await;
        driver_media.set_room_auth(None);
    });

    Ok(SignalingHandle {
        self_peer_id,
        resume_token,
        initial_snapshot,
        outbound_tx,
        cancel_tx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_leave_close_code_wins_over_transient_drop() {
        let (tx, mut rx) = watch::channel(CloseIntent::Running);
        assert_eq!(u16::from((*rx.borrow()).frame().code), 4006);
        request_close(&tx, CloseIntent::Reconnect);
        assert_eq!(*rx.borrow_and_update(), CloseIntent::Reconnect);
        assert_eq!(u16::from((*rx.borrow()).frame().code), 4006);
        request_close(&tx, CloseIntent::Leave);
        // Drop after explicit room exit must not downgrade its close code.
        request_close(&tx, CloseIntent::Reconnect);
        assert_eq!(*rx.borrow_and_update(), CloseIntent::Leave);
        let frame = (*rx.borrow()).frame();
        assert_eq!(u16::from(frame.code), 4000);
        assert_eq!(frame.reason.as_str(), "Room left");
    }

    #[test]
    fn rtc_signal_membership_must_come_from_authoritative_snapshot() {
        let authoritative = HashSet::from([PeerId::from("peer-a")]);
        assert!(is_authoritative_peer(&authoritative, "peer-a"));
        assert!(!is_authoritative_peer(&authoritative, "departed-peer"));
    }

    #[test]
    fn build_room_ws_url_converts_http_and_https_cleanly() {
        let rid = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijk012345";
        assert_eq!(
            build_room_ws_url("https://lightlive-signaling.528500308.workers.dev/", rid).unwrap(),
            format!("wss://lightlive-signaling.528500308.workers.dev/v1/rooms/{rid}/ws")
        );
        assert_eq!(
            build_room_ws_url("http://127.0.0.1:8787", rid).unwrap(),
            format!("ws://127.0.0.1:8787/v1/rooms/{rid}/ws")
        );
        assert_eq!(
            build_room_ws_url("wss://example.com/", rid).unwrap(),
            format!("wss://example.com/v1/rooms/{rid}/ws")
        );
        assert!(build_room_ws_url("ftp://bad.host", rid).is_err());
    }

    #[test]
    fn parse_turn_credentials_supports_string_and_array_urls() {
        let val = json!({
            "expiresAtMs": 1700003600000u64,
            "iceServers": [
                { "urls": "stun:stun.cloudflare.com:3478" },
                {
                    "urls": ["turn:turn.cloudflare.com:3478?transport=udp", "turns:turn.cloudflare.com:5349?transport=tcp"],
                    "username": "u123",
                    "credential": "p456"
                }
            ]
        });
        let (servers, exp) = parse_turn_credentials_json(&val);
        assert_eq!(exp, 1_700_003_600_000);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, vec!["stun:stun.cloudflare.com:3478"]);
        assert_eq!(servers[1].urls.len(), 2);
        assert_eq!(servers[1].username, "u123");
        assert_eq!(servers[1].password, "p456");
    }

    #[test]
    fn serialize_outbound_signal_matches_worker_schema() {
        let sdp_txt = serialize_outbound_signal(OutboundSignal::Sdp {
            to_peer_id: "peer-b".into(),
            media_epoch: 2,
            sdp_type: "offer".into(),
            sdp: "v=0\r\n".into(),
            dtls_proof: Some("abcd".into()),
        })
        .unwrap();
        let parsed: Value = serde_json::from_str(&sdp_txt).unwrap();
        assert_eq!(parsed["v"], 1);
        assert_eq!(parsed["type"], "rtc_signal");
        assert_eq!(parsed["payload"]["toPeerId"], "peer-b");
        assert_eq!(parsed["payload"]["kind"], "offer");
        assert_eq!(parsed["payload"]["data"]["sdp"], "v=0\r\n");
        assert_eq!(parsed["payload"]["dtlsProof"], "abcd");

        let ice_txt = serialize_outbound_signal(OutboundSignal::IceCandidate {
            to_peer_id: "peer-b".into(),
            media_epoch: 2,
            candidate: IceCandidatePayload {
                sdp_mid: "0".into(),
                sdp_mline_index: 0,
                candidate: "candidate:1 1 udp 1 127.0.0.1 9999 typ host".into(),
            },
        })
        .unwrap();
        let parsed_ice: Value = serde_json::from_str(&ice_txt).unwrap();
        assert_eq!(parsed_ice["payload"]["kind"], "ice");
        assert_eq!(parsed_ice["payload"]["data"]["sdpMid"], "0");
    }
}
