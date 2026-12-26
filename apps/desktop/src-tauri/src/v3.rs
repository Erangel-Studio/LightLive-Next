//! Native V3 tools: room-scoped consent on the authenticated, ordered file DataChannel.
//! IPC cannot choose filesystem paths or arbitrary network destinations.
use crate::wiring::AppRuntime;
use ll_media::{
    FileTransferControlMsg as FileMsg, FileTransferSession, InboundFileOffer, InboundTransferState,
    OutboundFileOptions, PingProbeControl as PingMsg, PingProbePacket, PingProbeSession,
    PingProbeState, PreparedFileTransfer, DEFAULT_PING_TIMEOUT_US, FILE_ASSEMBLY_TTL_MS,
    FILE_CHUNK_HEADER_LEN, FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES, PING_PROBE_PACKET_LEN,
};
use ll_proto::{ErrorCode, LlError, RoomPhase};
use ll_updater::{CrashConsentChoice, CrashUploadDecision};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, MutexGuard, Once};
use std::time::Duration;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

pub(crate) fn require_main(window: &tauri::WebviewWindow) -> Result<(), LlError> {
    if window.label() != "main" {
        return Err(invalid("仅限主窗口"));
    }
    Ok(())
}
fn invalid(s: &str) -> LlError {
    LlError::with_detail(ErrorCode::InvalidState, s)
}
fn internal() -> LlError {
    LlError::new(ErrorCode::Internal)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "protocol", content = "msg", rename_all = "camelCase")]
enum Wire {
    File(FileMsg),
    Ping(PingMsg),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Outbound {
    transfer_id: String,
    file_name: String,
    byte_len: usize,
    sent_bytes: usize,
    state: &'static str,
    #[serde(skip)]
    touched: u64,
    #[serde(skip)]
    chunks: Option<Vec<Vec<u8>>>,
}

pub struct Session {
    epoch: u64,
    file: FileTransferSession,
    ping: PingProbeSession,
    outbound: BTreeMap<String, Outbound>,
    last_error: Option<&'static str>,
}
impl Default for Session {
    fn default() -> Self {
        Self {
            epoch: 0,
            file: FileTransferSession::new().with_non_image_only_inbound(true),
            ping: PingProbeSession::new(),
            outbound: BTreeMap::new(),
            last_error: None,
        }
    }
}

fn lock(rt: &AppRuntime) -> Result<MutexGuard<'_, Session>, LlError> {
    rt.v3.lock().map_err(|_| internal())
}
fn changed(rt: &AppRuntime) {
    rt.emit_custom_event("ll://v3_changed", ());
}
pub fn reset(rt: &AppRuntime) {
    if let Ok(mut s) = rt.v3.lock() {
        let epoch = s.epoch.wrapping_add(1);
        *s = Session {
            epoch,
            ..Default::default()
        };
    }
    changed(rt);
}
fn peers(rt: &AppRuntime) -> Vec<String> {
    if rt.real_media.is_none() {
        return Vec::new();
    }
    let Ok(room) = rt.session.read() else {
        return Vec::new();
    };
    if room.phase != RoomPhase::Active {
        return Vec::new();
    }
    room.coord
        .as_ref()
        .map(|c| {
            c.peers
                .iter()
                .filter(|p| Some(&p.peer_id) != room.self_peer_id.as_ref())
                .map(|p| p.peer_id.clone())
                .collect()
        })
        .unwrap_or_default()
}
fn epoch(rt: &AppRuntime, peer: &str) -> Result<u64, LlError> {
    if rt.real_media.is_none() || !peers(rt).iter().any(|id| id == peer) {
        return Err(invalid("对端不在当前实时房间"));
    }
    Ok(lock(rt)?.epoch)
}
fn current(rt: &AppRuntime, peer: &str, generation: u64) -> Result<(), LlError> {
    if epoch(rt, peer)? == generation {
        Ok(())
    } else {
        Err(invalid("房间连接已变化"))
    }
}
// A send may wait for SCTP backpressure. Check the current consent on every poll,
// including the poll that actually enqueues bytes, not just before the first await.
// No std mutex guard survives a Pending return.
async fn send_permitted(
    rt: &AppRuntime,
    peer: &str,
    generation: u64,
    bytes: &[u8],
    permitted: impl Fn(&Session) -> bool + Send + Sync,
) -> Result<(), LlError> {
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    let engine = rt
        .real_media
        .as_ref()
        .ok_or_else(|| invalid("无实时数据通道"))?;
    let id = peer.to_owned();
    let mut op = std::pin::pin!(engine.send_file_bytes(&id, bytes));
    poll_fn(|cx| {
        if !peers(rt).iter().any(|id| id == peer) {
            return Poll::Ready(Err(invalid("对端已离开")));
        }
        let s = match lock(rt) {
            Ok(s) => s,
            Err(e) => return Poll::Ready(Err(e)),
        };
        if s.epoch != generation || !permitted(&s) {
            return Poll::Ready(Err(invalid("操作已撤销")));
        }
        op.as_mut().poll(cx)
    })
    .await
}
async fn send_ping(
    rt: &AppRuntime,
    peer: &str,
    generation: u64,
    packet: PingProbePacket,
) -> Result<(), LlError> {
    send_permitted(rt,peer,generation,&packet.encode(),|s|
        matches!(s.ping.state(),PingProbeState::Active{peer_id,session_id,..} if peer_id==peer && *session_id==packet.session_id)).await
}
async fn control(rt: &AppRuntime, peer: &str, generation: u64, msg: Wire) -> Result<(), LlError> {
    let bytes = serde_json::to_vec(&msg).map_err(|_| internal())?;
    send_permitted(rt,peer,generation,&bytes,|s|match &msg{
        Wire::File(FileMsg::Offer{transfer_id,..})=>s.file.is_mutually_enabled(peer) &&
            s.outbound.get(peer).is_some_and(|o|o.transfer_id==*transfer_id && o.state=="offered"),
        Wire::File(FileMsg::Accept{transfer_id})=>s.file.is_mutually_enabled(peer) &&
            s.file.list_inbound_summaries().iter().any(|f| f.peer_id==peer && f.transfer_id==*transfer_id && f.state==InboundTransferState::Receiving),
        Wire::File(FileMsg::OptIn{enabled})=>s.file.consent_state(peer).local_enabled==*enabled,
        Wire::Ping(PingMsg::Request{..})=>matches!(s.ping.state(),PingProbeState::Requested{target_peer_id,..} if target_peer_id==peer),
        Wire::Ping(PingMsg::Accept{session_id})=>matches!(s.ping.state(),PingProbeState::Active{peer_id,session_id:local,..} if peer_id==peer && local==session_id),
        _=>true,
    }).await
}

fn target(ping: &PingProbeSession) -> Option<String> {
    match ping.state() {
        PingProbeState::Active { peer_id, .. } => Some(peer_id.clone()),
        PingProbeState::Requested { target_peer_id, .. } => Some(target_peer_id.clone()),
        PingProbeState::Idle => ping.pending_incoming().map(|p| p.from_peer_id.clone()),
    }
}

#[tauri::command]
pub fn tools_v3_status(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<Value, LlError> {
    require_main(&window)?;
    let members = peers(&runtime);
    let s = lock(&runtime)?;
    let consent: BTreeMap<_, _> = members
        .iter()
        .map(|id| (id, s.file.consent_state(id)))
        .collect();
    let outbound: Vec<_> = s
        .outbound
        .iter()
        .map(|(peer, item)| {
            let mut v = json!(item);
            v["peerId"] = json!(peer);
            v
        })
        .collect();
    Ok(
        json!({"peers":consent, "inbound":s.file.list_inbound_summaries(), "outbound":outbound,"lastError":s.last_error,
        "ping":{"state":s.ping.state(),"incoming":s.ping.pending_incoming(),"stats":s.ping.stats()}}),
    )
}

#[tauri::command]
pub async fn tools_set_file_transfer_enabled(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_id: String,
    enabled: bool,
) -> Result<bool, LlError> {
    require_main(&window)?;
    let gen = epoch(&runtime, &peer_id)?;
    let msg = {
        let mut s = lock(&runtime)?;
        if !enabled {
            s.outbound.remove(&peer_id);
        }
        s.file.set_local_enabled(&peer_id, enabled)
    };
    if let Err(e) = control(&runtime, &peer_id, gen, Wire::File(msg)).await {
        if enabled && current(&runtime, &peer_id, gen).is_ok() {
            lock(&runtime)?.file.set_local_enabled(&peer_id, false);
        }
        changed(&runtime);
        return Err(e);
    }
    changed(&runtime);
    Ok(lock(&runtime)?.file.is_mutually_enabled(&peer_id))
}

fn add_offer(
    s: &mut Session,
    peer: &str,
    p: PreparedFileTransfer,
    now: u64,
) -> Result<FileMsg, LlError> {
    if s.outbound
        .get(peer)
        .is_some_and(|o| matches!(o.state, "offered" | "sending" | "awaitingReceipt"))
    {
        return Err(invalid("对端已有进行中的文件传输"));
    }
    s.outbound.insert(
        peer.to_owned(),
        Outbound {
            transfer_id: p.transfer_id,
            file_name: p.sanitized_name,
            byte_len: p.byte_len,
            sent_bytes: 0,
            state: "offered",
            touched: now,
            chunks: Some(p.chunks),
        },
    );
    Ok(p.offer_msg)
}

#[tauri::command]
pub async fn tools_file_offer(
    window: tauri::WebviewWindow,
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_id: String,
    anonymize_name: bool,
) -> Result<bool, LlError> {
    require_main(&window)?;
    let _picker = runtime
        .v3_picker
        .try_acquire()
        .map_err(|_| invalid("已有文件选择或保存进行中"))?;
    let gen = epoch(&runtime, &peer_id)?;
    if !lock(&runtime)?.file.is_mutually_enabled(&peer_id) {
        return Err(invalid("双方须先开启文件互传"));
    }
    let choice =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_file())
            .await
            .map_err(|_| internal())?;
    let Some(choice) = choice else {
        return Ok(false);
    };
    current(&runtime, &peer_id, gen)?;
    let path = choice.into_path().map_err(|_| invalid("仅支持本地文件"))?;
    let (name, bytes) = tauri::async_runtime::spawn_blocking(move || {
        use std::io::Read;
        let meta = std::fs::symlink_metadata(&path).map_err(|_| invalid("无法读取所选文件"))?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FILE_TRANSFER_BYTES as u64 {
            return Err(invalid("仅支持非空普通文件，最大 10 MiB"));
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| invalid("文件名无效"))?
            .to_owned();
        let file = std::fs::File::open(&path).map_err(|_| invalid("无法打开所选文件"))?;
        if !file.metadata().map_err(|_| internal())?.is_file() {
            return Err(invalid("需要普通文件"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE_TRANSFER_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid("读取失败"))?;
        if bytes.len() > MAX_FILE_TRANSFER_BYTES {
            return Err(invalid("超过 10 MiB"));
        }
        Ok::<_, LlError>((name, bytes))
    })
    .await
    .map_err(|_| internal())??;
    current(&runtime, &peer_id, gen)?;
    let msg = {
        let mut s = lock(&runtime)?;
        let p = s.file.prepare_outbound_file(
            &peer_id,
            &name,
            &bytes,
            OutboundFileOptions {
                non_image_only: true,
                anonymize_name,
                mime: None,
            },
        )?;
        add_offer(&mut s, &peer_id, p, AppRuntime::now_ms())?
    };
    if let Err(e) = control(&runtime, &peer_id, gen, Wire::File(msg)).await {
        if current(&runtime, &peer_id, gen).is_ok() {
            lock(&runtime)?.outbound.remove(&peer_id);
        }
        changed(&runtime);
        return Err(e);
    }
    changed(&runtime);
    Ok(true)
}

#[tauri::command]
pub async fn tools_file_decide(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_id: String,
    transfer_id: String,
    accept: bool,
) -> Result<(), LlError> {
    require_main(&window)?;
    let gen = epoch(&runtime, &peer_id)?;
    let msg = {
        let mut s = lock(&runtime)?;
        if accept {
            s.file
                .accept_offer(&peer_id, &transfer_id, AppRuntime::now_ms())?
        } else {
            s.file.reject_or_cancel(&peer_id, &transfer_id, None)?
        }
    };
    let result = control(&runtime, &peer_id, gen, Wire::File(msg)).await;
    if result.is_err() && accept && current(&runtime, &peer_id, gen).is_ok() {
        let _ = lock(&runtime)?
            .file
            .reject_or_cancel(&peer_id, &transfer_id, None);
    }
    changed(&runtime);
    result
}

#[tauri::command]
pub async fn tools_file_save(
    window: tauri::WebviewWindow,
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_id: String,
    transfer_id: String,
    warning_accepted: bool,
) -> Result<bool, LlError> {
    require_main(&window)?;
    let _picker = runtime
        .v3_picker
        .try_acquire()
        .map_err(|_| invalid("已有文件选择或保存进行中"))?;
    let gen = epoch(&runtime, &peer_id)?;
    let name = {
        let s = lock(&runtime)?;
        let found = s
            .file
            .list_inbound_summaries()
            .into_iter()
            .find(|f| {
                f.peer_id == peer_id
                    && f.transfer_id == transfer_id
                    && f.state == InboundTransferState::ManualSaveRequired
            })
            .ok_or_else(|| invalid("文件尚不可保存"))?;
        if found.requires_manual_warning && !warning_accepted {
            return Err(invalid("可执行文件需要明确确认"));
        }
        found.file_name
    };
    let choice = tauri::async_runtime::spawn_blocking(move || {
        app.dialog().file().set_file_name(name).blocking_save_file()
    })
    .await
    .map_err(|_| internal())?;
    let Some(choice) = choice else {
        return Ok(false);
    };
    let path = choice.into_path().map_err(|_| invalid("仅支持本地文件"))?;
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(ll_media::is_dangerous_executable)
        && !warning_accepted
    {
        return Err(invalid("目标扩展名需要明确的可执行文件警告确认"));
    }
    current(&runtime, &peer_id, gen)?;
    // Serialize the short local commit with room revocation. No caller path/remote write or execution.
    let rt = runtime.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        save_selected(&rt, &peer_id, gen, &transfer_id, warning_accepted, &path)
    })
    .await
    .map_err(|_| internal())??;
    changed(&runtime);
    Ok(true)
}

fn save_selected(
    rt: &AppRuntime,
    peer_id: &str,
    gen: u64,
    transfer_id: &str,
    warning_accepted: bool,
    path: &std::path::Path,
) -> Result<(), LlError> {
    use std::io::Write;
    current(rt, peer_id, gen)?;
    // Copy only the capped, verified buffer after the user chose a destination;
    // a slow filesystem must not hold the consent/remote-stop mutex.
    let bytes = {
        let s = lock(rt)?;
        if s.epoch != gen {
            return Err(invalid("房间已变化"));
        }
        s.file
            .completed_bytes_for_manual_save(peer_id, transfer_id, warning_accepted)?
            .to_owned()
    };
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| invalid("请选择可写且尚不存在的目标文件"))?;
    if dst.write_all(&bytes).and_then(|_| dst.sync_all()).is_err() {
        drop(dst);
        let _ = std::fs::remove_file(path);
        return Err(invalid("保存失败，可重新选择位置"));
    }
    // A room may have closed while its user-initiated disk write finished.
    // Never consume an entry from a subsequent room generation.
    if let Ok(mut s) = lock(rt) {
        if s.epoch == gen {
            let _ = s.file.take_completed_for_manual_save(peer_id, transfer_id);
        }
    }
    Ok::<_, LlError>(())
}

#[tauri::command]
pub async fn tools_ping_request(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_id: String,
) -> Result<(), LlError> {
    require_main(&window)?;
    let gen = epoch(&runtime, &peer_id)?;
    let msg = lock(&runtime)?
        .ping
        .request_probe(&peer_id, AppRuntime::now_ms())?;
    let result = control(&runtime, &peer_id, gen, Wire::Ping(msg)).await;
    if result.is_err() && current(&runtime, &peer_id, gen).is_ok() {
        lock(&runtime)?.ping.disconnect();
    }
    changed(&runtime);
    result
}

#[tauri::command]
pub async fn tools_ping_decide(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_id: String,
    accept: bool,
) -> Result<(), LlError> {
    require_main(&window)?;
    let gen = epoch(&runtime, &peer_id)?;
    let msg = {
        let mut s = lock(&runtime)?;
        if accept {
            s.ping
                .accept_incoming(&peer_id, rand::random::<u32>().max(1), AppRuntime::now_ms())?
        } else {
            s.ping.reject_incoming(&peer_id, None)?
        }
    };
    let result = control(&runtime, &peer_id, gen, Wire::Ping(msg)).await;
    if result.is_err() && current(&runtime, &peer_id, gen).is_ok() {
        lock(&runtime)?.ping.disconnect();
    }
    changed(&runtime);
    result
}

pub async fn stop_ping(rt: &AppRuntime) -> Result<(), LlError> {
    let (to, gen, msg) = {
        let mut s = lock(rt)?;
        (target(&s.ping), s.epoch, s.ping.disconnect())
    };
    changed(rt); // local termination is immediate, even when the channel has gone away.
    if let Some(to) = to {
        control(rt, &to, gen, Wire::Ping(msg)).await?;
    }
    Ok(())
}
#[tauri::command]
pub async fn tools_ping_disconnect(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<(), LlError> {
    require_main(&window)?;
    stop_ping(&runtime).await
}

fn apply_ping(s: &mut Session, peer: &str, msg: PingMsg, now: u64) -> Result<(), LlError> {
    match msg {
        PingMsg::Request { .. } => {
            if s.ping.pending_incoming().is_some() {
                return Err(invalid("已有待审批探针请求"));
            }
            s.ping.receive_request(peer, now)
        }
        PingMsg::Accept { session_id } => s.ping.handle_accept(peer, session_id, now),
        PingMsg::Reject { .. } => s.ping.handle_reject(peer),
        PingMsg::Stop { session_id } => {
            if target(&s.ping).as_deref() != Some(peer) {
                return Err(invalid("探针会话不匹配"));
            }
            s.ping.handle_remote_stop(session_id);
            Ok(())
        }
    }
}

enum Action {
    None,
    Reply(Wire),
    SendFile(String, Vec<Vec<u8>>),
}
fn apply_file(s: &mut Session, peer: &str, msg: FileMsg, now: u64) -> Result<Action, LlError> {
    match msg {
        FileMsg::OptIn { enabled } => {
            s.file.apply_remote_opt_in(peer, enabled);
            if !enabled {
                s.outbound.remove(peer);
            }
        }
        FileMsg::Offer {
            transfer_id,
            file_name,
            byte_len,
            total_chunks,
            sha256,
            mime,
            requires_manual_warning,
        } => {
            if s.file
                .receive_offer(
                    peer,
                    InboundFileOffer {
                        transfer_id: transfer_id.clone(),
                        file_name,
                        byte_len,
                        total_chunks,
                        sha256,
                        mime,
                        requires_manual_warning,
                    },
                    now,
                )
                .is_err()
            {
                return Ok(Action::Reply(Wire::File(FileMsg::Reject {
                    transfer_id,
                    reason: Some("offer unavailable".into()),
                })));
            }
        }
        FileMsg::Accept { transfer_id } => {
            if !s.file.is_mutually_enabled(peer) {
                return Err(invalid("双方未授权"));
            }
            let out = s
                .outbound
                .get_mut(peer)
                .filter(|o| o.transfer_id == transfer_id && o.state == "offered")
                .ok_or_else(|| invalid("无匹配的文件请求"))?;
            let chunks = out
                .chunks
                .take()
                .ok_or_else(|| invalid("文件已发送或已失效"))?;
            out.state = "sending";
            out.touched = now;
            return Ok(Action::SendFile(transfer_id, chunks));
        }
        FileMsg::Reject { transfer_id, .. } | FileMsg::Cancel { transfer_id } => {
            if let Some(out) = s
                .outbound
                .get_mut(peer)
                .filter(|o| o.transfer_id == transfer_id)
            {
                out.state = "rejected";
                out.chunks = None;
            } else {
                let _ = s.file.reject_or_cancel(peer, &transfer_id, None)?;
            }
        }
        FileMsg::Complete { transfer_id, ok } => {
            let out = s
                .outbound
                .get_mut(peer)
                .filter(|o| o.transfer_id == transfer_id && o.state == "awaitingReceipt")
                .ok_or_else(|| invalid("文件确认不匹配"))?;
            out.state = if ok { "complete" } else { "failed" };
            out.chunks = None;
        }
    }
    Ok(Action::None)
}
fn parse_wire(bytes: &[u8]) -> Option<Wire> {
    if bytes.first() != Some(&b'{') || bytes.len() > 4096 {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

pub(crate) fn inbound_epoch(rt: &AppRuntime, peer: &str) -> Result<u64, LlError> {
    epoch(rt, peer)
}

#[cfg(test)]
pub async fn receive(rt: &Arc<AppRuntime>, peer: &str, bytes: &[u8]) -> Result<(), LlError> {
    receive_at_epoch(rt, peer, bytes, epoch(rt, peer)?).await
}

pub(crate) async fn receive_at_epoch(
    rt: &Arc<AppRuntime>,
    peer: &str,
    bytes: &[u8],
    gen: u64,
) -> Result<(), LlError> {
    current(rt, peer, gen)?;
    if bytes.len() > FILE_CHUNK_SIZE + FILE_CHUNK_HEADER_LEN {
        return Err(invalid("文件通道消息超限"));
    }
    let now = AppRuntime::now_ms();
    if let Some(packet) =
        PingProbePacket::decode(bytes).filter(|_| bytes.len() == PING_PROBE_PACKET_LEN)
    {
        let reply = {
            let mut s = lock(rt)?;
            if s.epoch != gen
                || !matches!(s.ping.state(),PingProbeState::Active{peer_id,..} if peer_id==peer)
            {
                return Err(invalid("探针未经对端同意"));
            }
            s.ping
                .handle_probe_packet(packet, rt.started_at.elapsed().as_micros() as u64)?
        };
        if let Some(reply) = reply {
            send_ping(rt, peer, gen, reply).await?;
        }
        return Ok(());
    }
    let (action, notify) = {
        let mut s = lock(rt)?;
        if s.epoch != gen {
            return Err(invalid("房间已变化"));
        }
        match parse_wire(bytes) {
            Some(Wire::File(msg)) => (apply_file(&mut s, peer, msg, now)?, true),
            Some(Wire::Ping(msg)) => {
                apply_ping(&mut s, peer, msg, now)?;
                (Action::None, true)
            }
            None => {
                let key = ll_media::decode_file_chunk(bytes)
                    .map(|h| uuid::Uuid::from_bytes(h.transfer_id).to_string());
                let known = key.filter(|id| {
                    s.file.list_inbound_summaries().iter().any(|f| {
                        f.peer_id == peer
                            && &f.transfer_id == id
                            && f.state == InboundTransferState::Receiving
                    })
                });
                match s.file.push_chunk(peer, bytes, now) {
                    Ok(summary) if summary.state == InboundTransferState::ManualSaveRequired => (
                        Action::Reply(Wire::File(FileMsg::Complete {
                            transfer_id: summary.transfer_id,
                            ok: true,
                        })),
                        true,
                    ),
                    Ok(summary) => (Action::None, summary.received_chunks.is_multiple_of(16)),
                    Err(err) => {
                        if let Some(id) = known {
                            let _ = s.file.reject_or_cancel(peer, &id, None);
                            s.last_error = Some("文件未通过完整性检查或传输已中止，未写入磁盘");
                            (
                                Action::Reply(Wire::File(FileMsg::Cancel { transfer_id: id })),
                                true,
                            )
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
        }
    };
    if notify {
        changed(rt);
    }
    match action {
        Action::Reply(msg) => control(rt, peer, gen, msg).await,
        Action::None => Ok(()),
        Action::SendFile(id, chunks) => {
            let peer = peer.to_owned();
            let rt = Arc::clone(rt);
            tauri::async_runtime::spawn(async move {
                let result = stream_file(&rt, &peer, gen, &id, chunks).await;
                if result.is_err() && current(&rt, &peer, gen).is_ok() {
                    if let Ok(mut s) = lock(&rt) {
                        if let Some(o) = s
                            .outbound
                            .get_mut(&peer)
                            .filter(|o| o.transfer_id == id && o.state != "rejected")
                        {
                            o.state = "failed";
                        }
                    }
                    let _ = control(
                        &rt,
                        &peer,
                        gen,
                        Wire::File(FileMsg::Cancel { transfer_id: id }),
                    )
                    .await;
                }
                changed(&rt);
            });
            Ok(())
        }
    }
}

async fn stream_file(
    rt: &AppRuntime,
    peer: &str,
    gen: u64,
    id: &str,
    chunks: Vec<Vec<u8>>,
) -> Result<(), LlError> {
    let count = chunks.len();
    for (i, chunk) in chunks.into_iter().enumerate() {
        {
            let mut s = lock(rt)?;
            if s.epoch != gen || !s.file.is_mutually_enabled(peer) {
                return Err(invalid("文件授权已撤销"));
            }
            let out = s
                .outbound
                .get_mut(peer)
                .filter(|o| o.transfer_id == id && o.state == "sending")
                .ok_or_else(|| invalid("文件请求已撤销"))?;
            // Arm the receipt before the last send so a fast remote ACK cannot race it.
            if i + 1 == count {
                out.state = "awaitingReceipt";
            }
        }
        send_permitted(rt, peer, gen, &chunk, |s| {
            s.file.is_mutually_enabled(peer)
                && s.outbound.get(peer).is_some_and(|o| {
                    o.transfer_id == id && matches!(o.state, "sending" | "awaitingReceipt")
                })
        })
        .await?;
        {
            let mut s = lock(rt)?;
            if let Some(out) = s.outbound.get_mut(peer).filter(|o| o.transfer_id == id) {
                out.sent_bytes += chunk.len().saturating_sub(FILE_CHUNK_HEADER_LEN);
                out.touched = AppRuntime::now_ms();
            }
        }
        if i % 16 == 0 {
            changed(rt);
        }
    }
    Ok(())
}

pub fn departed(rt: &AppRuntime, peer: &str) {
    if let Ok(mut s) = lock(rt) {
        s.file.forget_peer(peer);
        s.outbound.remove(peer);
        if target(&s.ping).as_deref() == Some(peer) {
            s.ping.disconnect();
        }
    }
    changed(rt);
}

pub fn start(rt: &Arc<AppRuntime>) {
    install_crash_hook(rt);
    let weak = Arc::downgrade(rt);
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let Some(rt) = weak.upgrade() else { break };
            let now = AppRuntime::now_ms();
            let us = rt.started_at.elapsed().as_micros() as u64;
            let (mut notify, send_tick) = {
                let Ok(mut s) = lock(&rt) else { continue };
                let mut changed_state = !s.file.gc_stalled(now).is_empty();
                for out in s.outbound.values_mut() {
                    if matches!(out.state, "offered" | "sending" | "awaitingReceipt")
                        && now.saturating_sub(out.touched) >= FILE_ASSEMBLY_TTL_MS
                    {
                        out.state = "failed";
                        out.chunks = None;
                        changed_state = true;
                    }
                }
                if s.ping
                    .pending_incoming()
                    .is_some_and(|p| now.saturating_sub(p.requested_at_ms) >= 30_000)
                    || matches!(s.ping.state(),PingProbeState::Requested{requested_at_ms,..} if now.saturating_sub(*requested_at_ms)>=30_000)
                {
                    s.ping.disconnect();
                    changed_state = true;
                }
                let peer = match s.ping.state() {
                    PingProbeState::Active { peer_id, .. } => Some(peer_id.clone()),
                    _ => None,
                };
                let packet = peer.and_then(|id| {
                    s.ping.expire_timed_out_pings(us, DEFAULT_PING_TIMEOUT_US);
                    s.ping.next_ping_packet(us).ok().map(|p| (id, s.epoch, p))
                });
                (changed_state, packet)
            };
            if let Some((peer, gen, packet)) = send_tick {
                if send_ping(&rt, &peer, gen, packet).await.is_err() {
                    if let Ok(mut s) = lock(&rt) {
                        if s.epoch == gen && target(&s.ping).as_deref() == Some(&peer) {
                            s.ping.disconnect();
                        }
                    }
                }
                notify = true;
            }
            if notify {
                changed(&rt);
            }
        }
    });
}

fn install_crash_hook(rt: &Arc<AppRuntime>) {
    static HOOK: Once = Once::new();
    let weak = Arc::downgrade(rt);
    HOOK.call_once(move || {
        std::panic::set_hook(Box::new(move |info| {
            if let Some(rt) = weak.upgrade() {
                let Ok(_writer) = rt.crash_io.try_lock() else {
                    return;
                };
                // Deliberately omit the raw panic payload, paths, room data and OS account names.
                let site = info
                    .location()
                    .map(|l| {
                        let name = l.file().rsplit(['/', '\\']).next().unwrap_or("rust");
                        format!("{name}:{}", l.line())
                    })
                    .unwrap_or_else(|| "unknown".into());
                let _ = rt.crash_store.record_sanitized(
                    &rt.app_version,
                    std::env::consts::OS,
                    &site,
                    "Unhandled Rust panic (payload omitted)",
                    &[],
                    AppRuntime::now_ms(),
                );
            }
            eprintln!("LightLive: unhandled Rust panic; diagnostic payload omitted");
        }));
    });
}
#[tauri::command]
pub fn crash_consent(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<String, LlError> {
    require_main(&window)?;
    let _guard = runtime.crash_io.lock().map_err(|_| internal())?;
    Ok(runtime.crash_store.consent()?.as_str().to_owned())
}
#[tauri::command]
pub fn crash_set_consent(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
    choice: String,
) -> Result<(), LlError> {
    require_main(&window)?;
    let _guard = runtime.crash_io.lock().map_err(|_| internal())?;
    runtime.crash_store.set_consent(
        CrashConsentChoice::parse(&choice).ok_or_else(|| invalid("未知崩溃报告授权选项"))?,
    )
}
#[tauri::command]
pub fn crash_preview(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
    id: String,
    decision: String,
) -> Result<Option<String>, LlError> {
    require_main(&window)?;
    let _guard = runtime.crash_io.lock().map_err(|_| internal())?;
    let d = match decision.as_str() {
        "allowOnce" => CrashUploadDecision::AllowOnce,
        "alwaysAllow" => CrashUploadDecision::AlwaysAllow,
        "deny" => CrashUploadDecision::Deny,
        _ => return Err(invalid("未知崩溃报告决定")),
    };
    Ok(runtime
        .crash_store
        .prepare_upload_payload(&id, d)?
        .map(|p| p.payload_json))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file_wire(s: &mut Session, sender: &str, msg: FileMsg, now: u64) -> Result<Action, LlError> {
        let bytes = serde_json::to_vec(&Wire::File(msg)).unwrap();
        let Some(Wire::File(msg)) = parse_wire(&bytes) else {
            panic!("wire decoding failed")
        };
        apply_file(s, sender, msg, now)
    }
    #[test]
    fn chosen_file_requires_both_opt_ins_acceptance_and_manual_save() {
        let mut a = Session::default();
        let mut b = Session::default();
        let data = vec![7u8; FILE_CHUNK_SIZE + 9];
        let opts = || OutboundFileOptions {
            non_image_only: true,
            anonymize_name: false,
            mime: None,
        };
        assert!(a
            .file
            .prepare_outbound_file("B", "fixture.exe", &data, opts())
            .is_err());
        let local = a.file.set_local_enabled("B", true);
        file_wire(&mut b, "A", local, 1).unwrap();
        assert!(a
            .file
            .prepare_outbound_file("B", "fixture.exe", &data, opts())
            .is_err());
        let local = b.file.set_local_enabled("A", true);
        file_wire(&mut a, "B", local, 2).unwrap();
        let prepared = a
            .file
            .prepare_outbound_file("B", "fixture.exe", &data, opts())
            .unwrap();
        let id = prepared.transfer_id.clone();
        let offer = add_offer(&mut a, "B", prepared, 3).unwrap();
        assert!(matches!(
            file_wire(&mut b, "A", offer, 3).unwrap(),
            Action::None
        ));
        let status = b.file.list_inbound_summaries().pop().unwrap();
        assert_eq!(status.state, InboundTransferState::Offered);
        assert!(status.requires_manual_warning);
        let accept = b.file.accept_offer("A", &id, 4).unwrap();
        let Action::SendFile(chosen, chunks) = file_wire(&mut a, "B", accept, 4).unwrap() else {
            panic!("missing send")
        };
        assert_eq!(chosen, id);
        assert!(b
            .file
            .completed_bytes_for_manual_save("A", &id, true)
            .is_err());
        for chunk in chunks {
            b.file.push_chunk("A", &chunk, 5).unwrap();
        }
        assert_eq!(
            b.file.list_inbound_summaries()[0].state,
            InboundTransferState::ManualSaveRequired
        );
        assert!(b
            .file
            .completed_bytes_for_manual_save("A", &id, false)
            .is_err());
        assert_eq!(
            b.file
                .completed_bytes_for_manual_save("A", &id, true)
                .unwrap(),
            data
        );
        assert_eq!(
            b.file
                .take_completed_for_manual_save("A", &id)
                .unwrap()
                .bytes,
            data
        );
        assert!(b.file.list_inbound_summaries().is_empty());
    }
    #[test]
    fn actual_rust_panic_hook_stores_no_raw_payload_and_respects_consent() {
        // Install the global hook only in a dedicated child test process, never
        // in another test's runtime or the user's desktop. No upload endpoint exists.
        const KEY: &str = "LIGHTLIVE_V3_SYNTHETIC_CRASH_DIR";
        if let Some(dir) = std::env::var_os(KEY) {
            let path = std::path::PathBuf::from(dir);
            let rt = Arc::new(AppRuntime::new_with_defaults(
                path.join("settings.json"),
                path.join("updates"),
                false,
            ));
            install_crash_hook(&rt);
            assert!(
                std::panic::catch_unwind(|| panic!("synthetic-private-marker-example")).is_err()
            );
            let items = rt.crash_store.list_reports().unwrap();
            assert_eq!(items.len(), 1);
            let summary = &items[0];
            assert_eq!(
                summary.sanitized_message,
                "Unhandled Rust panic (payload omitted)"
            );
            assert!(!summary.panic_location.contains(['/', '\\']));
            let body = rt
                .crash_store
                .prepare_upload_payload(&summary.id, CrashUploadDecision::AllowOnce)
                .unwrap()
                .unwrap()
                .payload_json;
            assert!(!body.contains("synthetic-private-marker"));
            assert_eq!(
                rt.crash_store.consent().unwrap(),
                CrashConsentChoice::AskEveryTime
            );
            rt.crash_store
                .set_consent(CrashConsentChoice::NeverUpload)
                .unwrap();
            assert!(rt
                .crash_store
                .prepare_upload_payload(&summary.id, CrashUploadDecision::AllowOnce)
                .unwrap()
                .is_none());
        } else {
            let dir =
                std::env::temp_dir().join(format!("ll-crash-fixture-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&dir).unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "v3::tests::actual_rust_panic_hook_stores_no_raw_payload_and_respects_consent",
                    "--nocapture",
                ])
                .env(KEY, &dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            assert!(!String::from_utf8_lossy(&out.stderr).contains("synthetic-private-marker"));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn probe_binds_request_accept_and_stop_to_intended_peer() {
        let mut a = Session::default();
        let mut b = Session::default();
        let req = a.ping.request_probe("B", 100).unwrap();
        apply_ping(&mut b, "A", req, 101).unwrap();
        assert!(a.ping.next_ping_packet(1).is_err());
        assert!(b.ping.next_ping_packet(1).is_err());
        let accept = b.ping.accept_incoming("A", 123, 102).unwrap();
        assert!(apply_ping(&mut a, "different-peer", accept.clone(), 102).is_err());
        apply_ping(&mut a, "B", accept, 102).unwrap();
        let packet = a.ping.next_ping_packet(1_000).unwrap().encode();
        let reply = b
            .ping
            .handle_probe_packet(PingProbePacket::decode(&packet).unwrap(), 1_100)
            .unwrap()
            .unwrap()
            .encode();
        a.ping
            .handle_probe_packet(PingProbePacket::decode(&reply).unwrap(), 3_000)
            .unwrap();
        assert_eq!(a.ping.stats().current_rtt_ms, 2.0);
        let stop = b.ping.disconnect();
        assert!(apply_ping(&mut a, "different-peer", stop.clone(), 104).is_err());
        apply_ping(&mut a, "B", stop, 104).unwrap();
        assert!(a.ping.next_ping_packet(4_000).is_err());
        assert!(b.ping.next_ping_packet(4_000).is_err());
    }
}

#[cfg(test)]
mod wire_tests;
