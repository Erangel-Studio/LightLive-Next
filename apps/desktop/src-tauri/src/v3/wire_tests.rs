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
        .unwrap()
        .encode();
    send(&a, "B", 0, &ping).await.unwrap();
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
