//! Two native libwebrtc endpoints. In-process SDP/ICE signaling, no STUN/TURN/WebSocket server,
//! no OS input/camera/mic, no Internet peer and no personal files. Native pickers are not automated.
use super::*;
use ll_media::{InboundMediaEvent, MediaEngine, MediaEngineConfig, OutboundSignal, RoomMediaAuth};
use ll_proto::{MediaEnginePort, PeerCapabilities, PeerSummary, RoomCoordSnapshot};
use std::path::Path;
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinHandle};

fn make_endpoint(
    dir: &Path,
    id: &str,
) -> (
    Arc<AppRuntime>,
    Arc<MediaEngine>,
    UnboundedReceiver<OutboundSignal>,
) {
    let keys = ll_crypto::derive_room_keys("V3LocalFixture2026").unwrap();
    let engine = Arc::new(MediaEngine::new(MediaEngineConfig {
        ice_servers: Vec::new(),
        auth: Some(RoomMediaAuth {
            self_peer_id: id.into(),
            room_id: keys.room_id,
            room_auth_key: Arc::new(keys.room_auth_key),
        }),
        ..Default::default()
    }));
    // Use OS hooks disabled. Install only the real data/media engine, not any native capture/input.
    let mut rt =
        AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("updates"), false);
    rt.real_media = Some(engine.clone());
    rt.media = engine.clone();
    let peers = ["A", "B"]
        .iter()
        .enumerate()
        .map(|(index, name)| PeerSummary {
            peer_id: (*name).into(),
            avatar_slot: index as u8,
            nickname: (*name).into(),
            platform: AppRuntime::current_platform(),
            capabilities: PeerCapabilities {
                can_share_audio: false,
                can_be_controlled_km: false,
                can_be_controlled_gamepad: false,
                can_decode_hevc: false,
                app_version: "fixture".into(),
            },
            voice_muted: true,
            joined_at_ms: 1,
        })
        .collect();
    rt.session.write().unwrap().on_welcome(
        id.into(),
        RoomCoordSnapshot {
            proto_version: 1,
            state_epoch: 1,
            coordinator_peer_id: "A".into(),
            peers,
            share: Default::default(),
            control: Default::default(),
        },
    );
    let signal = engine.take_outbound_signals().unwrap();
    (Arc::new(rt), engine, signal)
}
fn bridge(
    from: &'static str,
    target: Arc<MediaEngine>,
    mut rx: UnboundedReceiver<OutboundSignal>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(signal) = rx.recv().await {
            match signal {
                OutboundSignal::Sdp {
                    media_epoch,
                    sdp_type,
                    sdp,
                    dtls_proof,
                    ..
                } => {
                    target
                        .handle_remote_sdp(
                            &from.into(),
                            media_epoch,
                            &sdp_type,
                            &sdp,
                            dtls_proof.as_deref(),
                        )
                        .await
                        .unwrap();
                }
                OutboundSignal::IceCandidate { candidate, .. } => {
                    // Candidate arrival may precede remote SDP; WebRTC also embeds host candidates.
                    let _ = target
                        .add_remote_ice_candidate(&from.into(), candidate)
                        .await;
                }
            }
        }
    })
}
fn pump(rt: Arc<AppRuntime>, engine: &MediaEngine) -> JoinHandle<()> {
    let mut events = engine.take_inbound_events().unwrap();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let InboundMediaEvent::FileChunk { peer_id, bytes } = event {
                receive(&rt, &peer_id, &bytes).await.unwrap();
            }
        }
    })
}
async fn eventually(label: &str, mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {label}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_sctp_file_accept_save_and_ping_stop() {
    let root = std::env::temp_dir().join(format!("lightlive-v3-fixture-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&root).unwrap();
    let (a, ea, sa) = make_endpoint(&root.join("a"), "A");
    let (b, eb, sb) = make_endpoint(&root.join("b"), "B");
    let handlers = [
        bridge("A", eb.clone(), sa),
        bridge("B", ea.clone(), sb),
        pump(a.clone(), &ea),
        pump(b.clone(), &eb),
    ];
    eb.connect_peer(&"A".into(), true).await.unwrap();
    ea.connect_peer(&"B".into(), false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !(ea.is_data_channel_open(&"B".into(), "file").await
            && eb.is_data_channel_open(&"A".into(), "file").await)
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("native ordered SCTP file channels opened");
    let bytes = vec![0x5C; FILE_CHUNK_SIZE * 2 + 9];
    assert!(!lock(&a).unwrap().file.is_mutually_enabled("B"));
    for (rt, id) in [(&a, "B"), (&b, "A")] {
        let msg = lock(rt).unwrap().file.set_local_enabled(id, true);
        control(rt, id, 0, Wire::File(msg)).await.unwrap();
    }
    eventually("bilateral opt in", || {
        lock(&a).unwrap().file.is_mutually_enabled("B")
            && lock(&b).unwrap().file.is_mutually_enabled("A")
    })
    .await;
    let (id, offer) = {
        let mut s = lock(&a).unwrap();
        let prepared = s
            .file
            .prepare_outbound_file("B", "synthetic.bin", &bytes, Default::default())
            .unwrap();
        (
            prepared.transfer_id.clone(),
            add_offer(&mut s, "B", prepared, AppRuntime::now_ms()).unwrap(),
        )
    };
    control(&a, "B", 0, Wire::File(offer)).await.unwrap();
    eventually("offer displayed", || {
        lock(&b)
            .unwrap()
            .file
            .list_inbound_summaries()
            .iter()
            .any(|f| {
                f.transfer_id == id
                    && f.state == InboundTransferState::Offered
                    && f.received_bytes == 0
            })
    })
    .await;
    let dest = root.join("user-selected.bin");
    assert!(!dest.exists());
    let accept = lock(&b)
        .unwrap()
        .file
        .accept_offer("A", &id, AppRuntime::now_ms())
        .unwrap();
    control(&b, "A", 0, Wire::File(accept)).await.unwrap();
    eventually("remote checksum receipt", || {
        lock(&a)
            .unwrap()
            .outbound
            .get("B")
            .is_some_and(|o| o.state == "complete")
    })
    .await;
    assert!(!dest.exists());
    std::fs::write(&dest, b"existing fixture").unwrap();
    assert!(save_selected(&b, "A", 0, &id, false, &dest).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"existing fixture");
    let dest2 = root.join("alternate.bin");
    save_selected(&b, "A", 0, &id, false, &dest2).unwrap();
    assert_eq!(std::fs::read(dest2).unwrap(), bytes);
    assert!(lock(&b).unwrap().file.list_inbound_summaries().is_empty());

    let request = lock(&a)
        .unwrap()
        .ping
        .request_probe("B", AppRuntime::now_ms())
        .unwrap();
    control(&a, "B", 0, Wire::Ping(request)).await.unwrap();
    eventually("ping request awaits peer", || {
        lock(&b).unwrap().ping.pending_incoming().is_some()
    })
    .await;
    assert!(lock(&a).unwrap().ping.next_ping_packet(1).is_err());
    let accept = lock(&b)
        .unwrap()
        .ping
        .accept_incoming("A", 1234, AppRuntime::now_ms())
        .unwrap();
    control(&b, "A", 0, Wire::Ping(accept)).await.unwrap();
    eventually("peer accepted probe", || {
        matches!(
            lock(&a).unwrap().ping.state(),
            PingProbeState::Active { .. }
        )
    })
    .await;
    let ping = lock(&a)
        .unwrap()
        .ping
        .next_ping_packet(a.started_at.elapsed().as_micros() as u64)
        .unwrap();
    send_ping(&a, "B", 0, ping).await.unwrap();
    eventually("native SCTP pong yields measured RTT", || {
        lock(&a).unwrap().ping.stats().sample_count == 1
    })
    .await;
    stop_ping(&b).await.unwrap();
    eventually("remote stop", || {
        matches!(lock(&a).unwrap().ping.state(), PingProbeState::Idle)
    })
    .await;
    assert!(lock(&a).unwrap().ping.next_ping_packet(100).is_err());
    for handle in handlers {
        handle.abort();
    }
    ea.shutdown_all().await;
    eb.shutdown_all().await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_sctp_revoked_or_departed_peer_cannot_resume_old_transfer_or_probe() {
    let root = std::env::temp_dir().join(format!("lightlive-v3-revoke-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&root).unwrap();
    let (a, ea, sa) = make_endpoint(&root.join("a"), "A");
    let (b, eb, sb) = make_endpoint(&root.join("b"), "B");
    // Keep positive fixture's strict pump. Here B's pump reports expected wire
    // rejections, rather than panicking or silently discarding them.
    let (errors_tx, mut errors_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut inbound = eb.take_inbound_events().unwrap();
    let b_pump = tokio::spawn({
        let b = b.clone();
        async move {
            while let Some(event) = inbound.recv().await {
                if let InboundMediaEvent::FileChunk { peer_id, bytes } = event {
                    if let Err(err) = receive(&b, &peer_id, &bytes).await {
                        errors_tx.send(err).unwrap();
                    }
                }
            }
        }
    });
    let handlers = [
        bridge("A", eb.clone(), sa),
        bridge("B", ea.clone(), sb),
        pump(a.clone(), &ea),
        b_pump,
    ];
    eb.connect_peer(&"A".into(), true).await.unwrap();
    ea.connect_peer(&"B".into(), false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !(ea.is_data_channel_open(&"B".into(), "file").await
            && eb.is_data_channel_open(&"A".into(), "file").await)
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("native file channels are open");

    for (rt, id) in [(&a, "B"), (&b, "A")] {
        let msg = lock(rt).unwrap().file.set_local_enabled(id, true);
        control(rt, id, 0, Wire::File(msg)).await.unwrap();
    }
    eventually("initial bilateral consent", || {
        lock(&a).unwrap().file.is_mutually_enabled("B")
            && lock(&b).unwrap().file.is_mutually_enabled("A")
    })
    .await;
    let bytes = vec![0x4B; FILE_CHUNK_SIZE + 9];
    let (old_id, old_chunks, old_offer) = {
        let mut s = lock(&a).unwrap();
        let p = s
            .file
            .prepare_outbound_file("B", "revoked.bin", &bytes, Default::default())
            .unwrap();
        (
            p.transfer_id.clone(),
            p.chunks.clone(),
            add_offer(&mut s, "B", p, AppRuntime::now_ms()).unwrap(),
        )
    };
    control(&a, "B", 0, Wire::File(old_offer)).await.unwrap();
    eventually("old offer received", || {
        lock(&b)
            .unwrap()
            .file
            .list_inbound_summaries()
            .iter()
            .any(|f| f.transfer_id == old_id && f.state == InboundTransferState::Offered)
    })
    .await;
    // Locally accept but deliberately hold the accept message from A. Send one
    // actual SCTP chunk as a controllable hostile/slow peer, not a timed race.
    lock(&b)
        .unwrap()
        .file
        .accept_offer("A", &old_id, AppRuntime::now_ms())
        .unwrap();
    ea.send_file_bytes(&"B".into(), &old_chunks[0])
        .await
        .unwrap();
    eventually("first chunk received before revocation", || {
        lock(&b)
            .unwrap()
            .file
            .list_inbound_summaries()
            .iter()
            .any(|f| f.transfer_id == old_id && f.received_chunks == 1)
    })
    .await;
    let revoke = lock(&b).unwrap().file.set_local_enabled("A", false);
    control(&b, "A", 0, Wire::File(revoke)).await.unwrap();
    eventually("revocation delivered", || {
        !lock(&a).unwrap().file.is_mutually_enabled("B")
    })
    .await;
    assert!(lock(&b).unwrap().file.list_inbound_summaries().is_empty());
    assert!(!lock(&a).unwrap().outbound.contains_key("B"));
    assert!(stream_file(&a, "B", 0, &old_id, old_chunks.clone())
        .await
        .is_err());
    ea.send_file_bytes(&"B".into(), &old_chunks[1])
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(8), errors_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(err.code, ErrorCode::InvalidState);
    assert!(lock(&b).unwrap().file.list_inbound_summaries().is_empty());
    let stale_dest = root.join("stale.bin");
    assert!(save_selected(&b, "A", 0, &old_id, false, &stale_dest).is_err());
    assert!(!stale_dest.exists());

    // Re-consenting does not make the old transfer ID or chunk valid again.
    let opt_in = lock(&b).unwrap().file.set_local_enabled("A", true);
    control(&b, "A", 0, Wire::File(opt_in)).await.unwrap();
    eventually("explicit re-consent delivered", || {
        lock(&a).unwrap().file.is_mutually_enabled("B")
    })
    .await;
    ea.send_file_bytes(&"B".into(), &old_chunks[1])
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(8), errors_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(err
        .detail
        .as_deref()
        .is_some_and(|s| s.contains("unknown transfer")));
    assert!(lock(&b).unwrap().file.list_inbound_summaries().is_empty());

    // A fresh user-authorized transfer completes in RAM only; a subsequent
    // room reset discards its save permission and any active latency probe.
    let (new_id, fresh_offer) = {
        let mut s = lock(&a).unwrap();
        let p = s
            .file
            .prepare_outbound_file("B", "fresh.bin", &bytes, Default::default())
            .unwrap();
        (
            p.transfer_id.clone(),
            add_offer(&mut s, "B", p, AppRuntime::now_ms()).unwrap(),
        )
    };
    assert_ne!(new_id, old_id);
    control(&a, "B", 0, Wire::File(fresh_offer)).await.unwrap();
    eventually("fresh offer displayed", || {
        lock(&b)
            .unwrap()
            .file
            .list_inbound_summaries()
            .iter()
            .any(|f| f.transfer_id == new_id && f.state == InboundTransferState::Offered)
    })
    .await;
    let accept = lock(&b)
        .unwrap()
        .file
        .accept_offer("A", &new_id, AppRuntime::now_ms())
        .unwrap();
    control(&b, "A", 0, Wire::File(accept)).await.unwrap();
    eventually("fresh checksum receipt", || {
        lock(&a)
            .unwrap()
            .outbound
            .get("B")
            .is_some_and(|o| o.state == "complete")
    })
    .await;
    assert_eq!(
        lock(&b)
            .unwrap()
            .file
            .completed_bytes_for_manual_save("A", &new_id, false)
            .unwrap(),
        bytes
    );
    let request = lock(&a)
        .unwrap()
        .ping
        .request_probe("B", AppRuntime::now_ms())
        .unwrap();
    control(&a, "B", 0, Wire::Ping(request)).await.unwrap();
    eventually("probe awaiting consent", || {
        lock(&b).unwrap().ping.pending_incoming().is_some()
    })
    .await;
    let accept = lock(&b)
        .unwrap()
        .ping
        .accept_incoming("A", 4231, AppRuntime::now_ms())
        .unwrap();
    control(&b, "A", 0, Wire::Ping(accept)).await.unwrap();
    eventually("probe consent delivered", || {
        matches!(
            lock(&a).unwrap().ping.state(),
            PingProbeState::Active { .. }
        )
    })
    .await;
    let ping = lock(&a)
        .unwrap()
        .ping
        .next_ping_packet(a.started_at.elapsed().as_micros() as u64)
        .unwrap();
    reset(&b);
    assert_eq!(epoch(&b, "A").unwrap(), 1);
    assert!(!lock(&b).unwrap().file.is_mutually_enabled("A"));
    assert!(lock(&b).unwrap().file.list_inbound_summaries().is_empty());
    assert!(matches!(
        lock(&b).unwrap().ping.state(),
        PingProbeState::Idle
    ));
    assert!(save_selected(&b, "A", 0, &new_id, false, &stale_dest).is_err());
    assert!(!stale_dest.exists());
    ea.send_file_bytes(&"B".into(), &ping.encode())
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(8), errors_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(err.code, ErrorCode::InvalidState);
    assert_eq!(lock(&b).unwrap().ping.stats().sample_count, 0);
    assert!(matches!(
        lock(&b).unwrap().ping.state(),
        PingProbeState::Idle
    ));

    // On a same-ID reentry A and B have no previous consent. The former peer
    // physically remains connected in this fixture to exercise stale packets.
    reset(&a);
    for (rt, id) in [(&a, "B"), (&b, "A")] {
        let msg = lock(rt).unwrap().file.set_local_enabled(id, true);
        control(rt, id, 1, Wire::File(msg)).await.unwrap();
    }
    eventually("fresh bilateral consent", || {
        lock(&a).unwrap().file.is_mutually_enabled("B")
            && lock(&b).unwrap().file.is_mutually_enabled("A")
    })
    .await;
    let saved_peer = {
        let mut room = b.session.write().unwrap();
        let coord = room.coord.as_mut().unwrap();
        let index = coord.peers.iter().position(|p| p.peer_id == "A").unwrap();
        coord.peers.remove(index)
    };
    departed(&b, "A");
    assert!(epoch(&b, "A").is_err());
    assert!(!lock(&b).unwrap().file.is_mutually_enabled("A"));
    ea.send_file_bytes(&"B".into(), &old_chunks[1])
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(8), errors_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(err.code, ErrorCode::InvalidState);
    b.session
        .write()
        .unwrap()
        .coord
        .as_mut()
        .unwrap()
        .peers
        .push(saved_peer);
    assert_eq!(epoch(&b, "A").unwrap(), 1);
    assert!(!lock(&b).unwrap().file.is_mutually_enabled("A"));
    assert!(lock(&b).unwrap().file.list_inbound_summaries().is_empty());
    assert!(lock(&b)
        .unwrap()
        .file
        .prepare_outbound_file("A", "unconsented.bin", &bytes, Default::default())
        .is_err());
    assert!(!stale_dest.exists());
    assert!(errors_rx.try_recv().is_err(), "no unexpected wire errors");

    for handle in handlers {
        handle.abort();
    }
    ea.shutdown_all().await;
    eb.shutdown_all().await;
    std::fs::remove_dir_all(root).unwrap();
}
