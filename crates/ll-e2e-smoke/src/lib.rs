//! Wave 1-Merge (`W1-M2`) real-wire 2-client headless E2E smoke test:
//! Launches live `wrangler dev` for `workers/signaling` and drives real Rust clients
//! (`ll-crypto` + `ll-room` + `ll-media` `libwebrtc` + real WebSockets + real SCTP DataChannels).

pub fn marker() -> &'static str {
    "ll-e2e-smoke"
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use ll_crypto::{derive_room_keys, generate_random_room_key};
    use ll_media::{
        is_polite_peer, IceCandidatePayload, InboundMediaEvent, MediaEngine, MediaEngineConfig,
        OutboundSignal, RoomMediaAuth,
    };
    use ll_proto::{
        DiagTimelineEntry, DiagnosticReport, ErrorCode, MediaEnginePort, MicPermState,
        QualityPresetId, RoomCoordSnapshot, ShareCoordStatus, WsEnvelope,
    };
    use ll_room::{audit_and_redact, RoomSession, SensitiveSecrets};
    use serde_json::{json, Value};
    use tokio_tungstenite::tungstenite::Message;

    fn test_engine(config: MediaEngineConfig) -> MediaEngine {
        let engine = MediaEngine::new(config);
        #[cfg(target_os = "windows")]
        if !engine.advertises_hardware_h264() {
            engine.set_video_encoder_preference(ll_proto::VideoEncoderPreference::Software);
            eprintln!("Windows smoke: no hardware MFT; explicit software encoder selected");
        }
        engine
    }

    struct WranglerGuard {
        child: Child,
        persist_dir: PathBuf,
    }
    impl Drop for WranglerGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.persist_dir);
        }
    }

    fn pick_free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.local_addr().unwrap().port()
    }

    async fn spawn_wrangler(port: u16) -> WranglerGuard {
        let worker_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../workers/signaling")
            .canonicalize()
            .expect("workers/signaling path");
        let persist_dir =
            std::env::temp_dir().join(format!("ll-wrangler-smoke-{}-{port}", std::process::id()));

        let pnpm_bin = if cfg!(target_os = "windows") {
            "pnpm.cmd"
        } else {
            "pnpm"
        };
        let child = Command::new(pnpm_bin)
            .args([
                "exec",
                "wrangler",
                "dev",
                "--ip",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--inspector-port",
                &pick_free_port().to_string(),
                "--persist-to",
                persist_dir.to_str().expect("utf8 temp dir"),
            ])
            .current_dir(&worker_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wrangler dev");

        let guard = WranglerGuard { child, persist_dir };
        let http = reqwest::Client::new();
        let health_url = format!("http://127.0.0.1:{port}/v1/health");
        for _ in 0..80 {
            if let Ok(resp) = http.get(&health_url).send().await {
                if resp.status().is_success() {
                    return guard;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        panic!("wrangler dev did not become healthy on port {port}");
    }

    type WsStream = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn ws_send(ws: &mut WsStream, msg_type: &str, payload: Value) {
        let env = WsEnvelope {
            v: 1,
            msg_type: msg_type.to_owned(),
            req_id: None,
            state_epoch: None,
            payload,
        };
        ws.send(Message::Text(serde_json::to_string(&env).unwrap().into()))
            .await
            .expect("ws send");
    }

    async fn ws_recv_json(ws: &mut WsStream) -> WsEnvelope<Value> {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
                .await
                .expect("ws recv timeout")
                .expect("ws stream open")
                .expect("ws frame ok");
            if let Message::Text(txt) = msg {
                if txt == "pong" {
                    continue;
                }
                return serde_json::from_str(&txt).expect("parse WsEnvelope");
            }
        }
    }

    async fn ws_recv_until_type(ws: &mut WsStream, expected: &str) -> WsEnvelope<Value> {
        for _ in 0..32 {
            let env = ws_recv_json(ws).await;
            if env.msg_type == expected {
                return env;
            }
        }
        panic!("did not receive ws message type {expected}");
    }

    fn hello_payload(nick: &str) -> Value {
        json!({
            "nickname": nick,
            "platform": "macos",
            "capabilities": {
                "canShareAudio": true,
                "canBeControlledKm": true,
                "canBeControlledGamepad": false,
                "canDecodeHevc": true,
                "appVersion": "1.0.0-rc1"
            }
        })
    }

    async fn forward_signal(ws: &mut WsStream, sig: OutboundSignal) {
        match sig {
            OutboundSignal::Sdp {
                to_peer_id,
                media_epoch,
                sdp_type,
                sdp,
                dtls_proof,
            } => {
                ws_send(
                    ws,
                    "rtc_signal",
                    json!({
                        "toPeerId": to_peer_id,
                        "mediaEpoch": media_epoch,
                        "kind": sdp_type,
                        "data": { "sdp": sdp },
                        "dtlsProof": dtls_proof,
                    }),
                )
                .await;
            }
            OutboundSignal::IceCandidate {
                to_peer_id,
                media_epoch,
                candidate,
            } => {
                ws_send(
                    ws,
                    "rtc_signal",
                    json!({
                        "toPeerId": to_peer_id,
                        "mediaEpoch": media_epoch,
                        "kind": "ice",
                        "data": {
                            "sdpMid": candidate.sdp_mid,
                            "sdpMlineIndex": candidate.sdp_mline_index,
                            "candidate": candidate.candidate,
                        },
                    }),
                )
                .await;
            }
        }
    }

    async fn apply_inbound_rtc_signal(engine: &MediaEngine, env: &WsEnvelope<Value>) {
        if env.msg_type != "rtc_signal" {
            return;
        }
        let from = env.payload["fromPeerId"].as_str().unwrap().to_owned();
        let media_epoch = env.payload["mediaEpoch"].as_u64().unwrap_or(1) as u32;
        let kind = env.payload["kind"].as_str().unwrap();
        match kind {
            "offer" | "answer" => {
                let sdp = env.payload["data"]["sdp"].as_str().unwrap();
                let proof = env.payload["dtlsProof"].as_str();
                engine
                    .handle_remote_sdp(&from, media_epoch, kind, sdp, proof)
                    .await
                    .expect("handle_remote_sdp with valid dtlsProof");
            }
            "ice" => {
                let cand = IceCandidatePayload {
                    sdp_mid: env.payload["data"]["sdpMid"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    sdp_mline_index: env.payload["data"]["sdpMlineIndex"].as_i64().unwrap_or(0)
                        as i32,
                    candidate: env.payload["data"]["candidate"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                };
                let _ = engine.add_remote_ice_candidate(&from, cand).await;
            }
            _ => {}
        }
    }

    #[tokio::test]
    async fn w1_m2_real_wire_two_client_signaling_webrtc_chat_and_swap_smoke() {
        let port = pick_free_port();
        let _wrangler = spawn_wrangler(port).await;

        let raw_key = generate_random_room_key();
        let derived = derive_room_keys(&raw_key).expect("derive_room_keys");
        assert_eq!(derived.room_id.len(), 43);

        // 1. Verify /v1/health and /v1/turn-credentials
        let http = reqwest::Client::new();
        let health: Value = http
            .get(format!("http://127.0.0.1:{port}/v1/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["protoVersion"], 1);

        let turn: Value = http
            .post(format!("http://127.0.0.1:{port}/v1/turn-credentials"))
            .json(&json!({ "roomId": derived.room_id }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(turn["iceServers"].is_array());
        assert!(turn["expiresAtMs"].as_u64().unwrap() > 0);
        assert_eq!(turn["relayAvailable"], false);
        assert!(turn["iceServers"].as_array().unwrap().iter().all(|server| {
            server.get("credential").is_none() && server.get("username").is_none()
        }));

        // 2. Connect Client A & Client B via real WebSocket to RoomCoordinatorDO
        let ws_url = format!("ws://127.0.0.1:{port}/v1/rooms/{}/ws", derived.room_id);
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let (mut ws_b, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

        ws_send(&mut ws_a, "hello", hello_payload("Alice")).await;
        let welcome_a = ws_recv_until_type(&mut ws_a, "welcome").await;
        let peer_a = welcome_a.payload["selfPeerId"].as_str().unwrap().to_owned();
        let resume_token_a = welcome_a.payload["resumeToken"].as_str().unwrap();
        let turn_url = format!("http://127.0.0.1:{port}/v1/turn-credentials");
        let unauthorized = http
            .post(&turn_url)
            .bearer_auth("00000000000000000000000000000000")
            .json(&json!({"roomId": derived.room_id, "peerId": peer_a}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), reqwest::StatusCode::FORBIDDEN);
        let authorized = http
            .post(&turn_url)
            .bearer_auth(resume_token_a)
            .json(&json!({"roomId": derived.room_id, "peerId": peer_a}))
            .send()
            .await
            .unwrap();
        assert!(authorized.status().is_success());
        let local_ice: Value = authorized.json().await.unwrap();
        assert!(local_ice["iceServers"].is_array());
        let snap_a0: RoomCoordSnapshot =
            serde_json::from_value(welcome_a.payload["snapshot"].clone()).unwrap();

        ws_send(&mut ws_b, "hello", hello_payload("Bob")).await;
        let welcome_b = ws_recv_until_type(&mut ws_b, "welcome").await;
        let peer_b = welcome_b.payload["selfPeerId"].as_str().unwrap().to_owned();
        let snap_b0: RoomCoordSnapshot =
            serde_json::from_value(welcome_b.payload["snapshot"].clone()).unwrap();
        assert_eq!(snap_b0.peers.len(), 2);

        let sync_a_join = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let snap_a1: RoomCoordSnapshot =
            serde_json::from_value(sync_a_join.payload["snapshot"].clone()).unwrap();
        assert_eq!(snap_a1.peers.len(), 2);

        // 3. Connect 3rd peer OK; 4th peer MUST be rejected with LL_E_ROOM_FULL
        let (mut ws_c, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        ws_send(&mut ws_c, "hello", hello_payload("Charlie")).await;
        let _welcome_c = ws_recv_until_type(&mut ws_c, "welcome").await;
        let _ = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;

        let (mut ws_d, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        ws_send(&mut ws_d, "hello", hello_payload("Dave")).await;
        let err_d = ws_recv_until_type(&mut ws_d, "error").await;
        assert_eq!(err_d.payload["code"], "LL_E_ROOM_FULL");
        let _ = ws_d.close(None).await;

        // Close Charlie so A & B test 2-peer room cleanly
        let _ = ws_c.close(None).await;
        let _ = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;

        // 4. Drive RoomSession state machines on A & B
        let mut sess_a = RoomSession::new();
        sess_a.begin_join("••••-••••".into(), "ll-img://localhost/nonceA".into());
        sess_a.on_welcome(peer_a.clone(), snap_a0);
        sess_a.apply_coord_snapshot(snap_a1);

        let mut sess_b = RoomSession::new();
        sess_b.begin_join("••••-••••".into(), "ll-img://localhost/nonceB".into());
        sess_b.on_welcome(peer_b.clone(), snap_b0);

        // 5. Real libwebrtc P2P connection between A & B through live Cloudflare DO signaling
        //    with mandatory HMAC-SHA256 `dtlsProof` verification!
        let auth_key = Arc::new(derived.room_auth_key);
        let engine_a = test_engine(MediaEngineConfig {
            auth: Some(RoomMediaAuth {
                room_id: derived.room_id.clone(),
                self_peer_id: peer_a.clone(),
                room_auth_key: auth_key.clone(),
            }),
            ..Default::default()
        });
        let engine_b = test_engine(MediaEngineConfig {
            auth: Some(RoomMediaAuth {
                room_id: derived.room_id.clone(),
                self_peer_id: peer_b.clone(),
                room_auth_key: auth_key,
            }),
            ..Default::default()
        });
        let mut out_a = engine_a.take_outbound_signals().unwrap();
        let mut out_b = engine_b.take_outbound_signals().unwrap();
        let mut in_b = engine_b.take_inbound_events().unwrap();
        // A synthetic frame source will be initialized only after authoritative share ownership,
        // so the initial polite/impolite offer ordering cannot omit its video m-line.
        let width = 640u32;
        let height = 360u32;
        let (video_tx, mut video_rx) = tokio::sync::mpsc::channel(8);
        engine_b.set_encoded_video_callback(Some(Arc::new(move |packet| {
            let _ = video_tx.try_send(packet);
        })));
        let (audio_tx, mut audio_rx) = tokio::sync::mpsc::channel(8);
        let expected_peer_a = peer_a.clone();
        let audio_observed = Arc::new(std::sync::Mutex::new((0usize, 0u32, 0u32, 0u16)));
        let observe_audio = Arc::clone(&audio_observed);
        engine_b.set_remote_audio_callback(Some(Arc::new(move |peer, pcm, rate, channels| {
            if let Ok(mut observed) = observe_audio.lock() {
                observed.0 += 1;
                observed.1 = rate;
                observed.2 = channels;
                observed.3 = observed.3.max(
                    pcm.iter()
                        .map(|sample| sample.unsigned_abs())
                        .max()
                        .unwrap_or(0),
                );
            }
            if peer == &expected_peer_a
                && rate == 48_000
                && channels == 1
                && pcm.iter().any(|sample| sample.unsigned_abs() > 100)
            {
                let _ = audio_tx.try_send(());
            }
        })));

        engine_a
            .connect_peer(&peer_b, is_polite_peer(&peer_a, &peer_b))
            .await
            .unwrap();
        engine_b
            .connect_peer(&peer_a, is_polite_peer(&peer_b, &peer_a))
            .await
            .unwrap();

        // Pump real SDP + ICE through live Cloudflare DO until SCTP `chat` opens on both ends
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if engine_a.is_data_channel_open(&peer_b, "chat").await
                && engine_b.is_data_channel_open(&peer_a, "chat").await
            {
                break;
            }
            tokio::select! {
                Some(sig) = out_a.recv() => {
                    forward_signal(&mut ws_a, sig).await;
                }
                Some(sig) = out_b.recv() => {
                    forward_signal(&mut ws_b, sig).await;
                }
                Some(Ok(Message::Text(txt))) = ws_a.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_a, &env).await;
                    }
                }
                Some(Ok(Message::Text(txt))) = ws_b.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_b, &env).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        assert!(
            engine_a.is_data_channel_open(&peer_b, "chat").await,
            "SCTP chat channel must open over real DO signaling"
        );

        // 6. Send real SCTP chat text & 40 KiB multi-chunk PNG image from A -> B
        let text_id = uuid::Uuid::now_v7().to_string();
        engine_a
            .send_chat_text(
                std::slice::from_ref(&peer_b),
                &text_id,
                "你好 LightLive Real-Wire!",
            )
            .await
            .expect("send SCTP chat text");

        let img_id = uuid::Uuid::now_v7().to_string();
        let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fake_png.extend(vec![0x5Au8; 40 * 1024]);
        engine_a
            .send_chat_image(
                std::slice::from_ref(&peer_b),
                &img_id,
                "image/png",
                &fake_png,
            )
            .await
            .expect("send SCTP chat image");

        let mut got_text = false;
        let mut got_img = false;
        let recv_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while (!got_text || !got_img) && tokio::time::Instant::now() < recv_deadline {
            if let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_millis(500), in_b.recv()).await
            {
                match ev {
                    InboundMediaEvent::ChatText { msg_id, body, .. } => {
                        assert_eq!(msg_id, text_id);
                        assert_eq!(body, "你好 LightLive Real-Wire!");
                        got_text = true;
                    }
                    InboundMediaEvent::ChatImage(img) => {
                        assert_eq!(img.msg_id, img_id);
                        assert_eq!(img.mime, "image/png");
                        assert_eq!(img.bytes, fake_png);
                        got_img = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_text, "Bob must receive SCTP chat text over real wire");
        assert!(
            got_img,
            "Bob must receive 40 KiB SCTP chunked image over real wire"
        );

        // 7. Real 2-phase atomic swap_share over live DO (cancel keeps A uninterrupted!)
        ws_send(
            &mut ws_a,
            "share_start",
            json!({
                "presetId": "office_1080p30",
                "sourceKind": "display",
                "sourceDisplayId": "D1",
                "displayWidth": 2560,
                "displayHeight": 1440,
                "hasAudio": true
            }),
        )
        .await;
        let sync_share = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;
        let snap_share: RoomCoordSnapshot =
            serde_json::from_value(sync_share.payload["snapshot"].clone()).unwrap();
        assert_eq!(snap_share.share.status, ShareCoordStatus::Active);
        assert_eq!(
            snap_share.share.sharer_peer_id.as_deref(),
            Some(peer_a.as_str())
        );
        let epoch1 = snap_share.share.share_epoch;

        engine_a.set_share_owner(epoch1, Some(&peer_a));
        engine_b.set_share_owner(epoch1, Some(&peer_a));
        engine_a.set_local_share_allowed(true);
        // Match the authoritative office_1080p30 share preset above. Its
        // maintain-resolution policy makes the exact 640x360 assertion valid.
        // Game720p60 deliberately allows bandwidth-driven spatial downscaling.
        engine_a
            .start_screen_video(width, height, QualityPresetId::Office1080p30)
            .await
            .expect("start synthetic video after share grant");
        // Real libwebrtc encode + DTLS/SRTP + receive tap over live local wire.
        // Never capture actual desktop/microphone: deterministic color bars and tone.
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        for (i, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = i % width as usize;
            pixel.copy_from_slice(if x < width as usize / 2 {
                &[50, 180, 20, 255]
            } else {
                &[220, 30, 200, 255]
            });
        }
        let tone: Vec<i16> = (0..480)
            .map(|i| ((i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin() * 6_000.0) as i16)
            .collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let mut got_video = false;
        let mut got_audio = false;
        let mut frame_index = 0u64;
        let mut tick_index = 0u64;
        let mut submitted_video = 0usize;
        let mut submitted_audio = 0usize;
        let origin_us = 1_000_000u64;
        let mut media_tick = tokio::time::interval(Duration::from_millis(10));
        media_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while tokio::time::Instant::now() < deadline && !(got_video && got_audio) {
            while let Ok(packet) = video_rx.try_recv() {
                assert_eq!(packet.share_epoch, epoch1);
                if packet.width == width as u16
                    && packet.height == height as u16
                    && packet.codec == ll_proto::VIDEO_CODEC_H264_ANNEXB
                    && !packet.payload.is_empty()
                    && packet.flags & ll_proto::VIDEO_FLAG_KEYFRAME != 0
                {
                    got_video = true;
                }
            }
            got_audio |= audio_rx.try_recv().is_ok();
            tokio::select! {
                Some(sig) = out_a.recv() => forward_signal(&mut ws_a, sig).await,
                Some(sig) = out_b.recv() => forward_signal(&mut ws_b, sig).await,
                Some(Ok(Message::Text(txt))) = ws_a.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_a, &env).await;
                    }
                }
                Some(Ok(Message::Text(txt))) = ws_b.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_b, &env).await;
                    }
                }
                _ = media_tick.tick() => {
                    // Real-time PCM source needs 480 samples every 10 ms; video ~33 ms.
                    submitted_audio += usize::from(engine_a.push_mic_audio_frame(&tone).await);
                    if tick_index.is_multiple_of(3) {
                        submitted_video += usize::from(engine_a.push_bgra_video_frame(
                            width, height, &bgra, origin_us + (frame_index + 1) * 33_333,
                        ));
                        frame_index += 1;
                    }
                    tick_index += 1;
                }
            }
        }
        if !(got_video && got_audio && submitted_video > 0 && submitted_audio > 0) {
            let tap = engine_b.video_tap_statistics();
            let sender_stats = engine_a.collect_stats().await;
            engine_a.shutdown_all().await;
            engine_b.shutdown_all().await;
            let observed = *audio_observed.lock().unwrap();
            panic!("real synthetic media failed: video={got_video} accepted={submitted_video}, audio={got_audio} accepted={submitted_audio}; callback frames/rate/channels/peak={observed:?}; receive tap={tap:?}; sender encoder={:?}", sender_stats.and_then(|stats| stats.encoder_details));
        }

        sess_a.apply_coord_snapshot(snap_share);
        assert_eq!(
            sess_a.request_reveal_key().unwrap_err().code,
            ErrorCode::KeyHiddenInShare
        );

        ws_send(
            &mut ws_b,
            "share_swap_req",
            json!({ "targetShareEpoch": epoch1 }),
        )
        .await;
        let sync_req = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;
        let swap_id = sync_req.payload["snapshot"]["share"]["pendingSwap"]["swapId"]
            .as_str()
            .unwrap()
            .to_owned();

        ws_send(
            &mut ws_a,
            "share_swap_decide",
            json!({ "swapId": swap_id, "decision": "approve" }),
        )
        .await;
        let _ = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;

        ws_send(&mut ws_b, "share_swap_cancel", json!({ "swapId": swap_id })).await;
        let sync_cancel = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;
        let snap_cancel: RoomCoordSnapshot =
            serde_json::from_value(sync_cancel.payload["snapshot"].clone()).unwrap();
        assert_eq!(
            snap_cancel.share.sharer_peer_id.as_deref(),
            Some(peer_a.as_str())
        );
        assert_eq!(snap_cancel.share.share_epoch, epoch1);
        assert_eq!(engine_a.share_epoch(), epoch1);

        // A canceled swap does not revoke the existing owner; a subsequent successful
        // swap MUST revoke the old source and deliver only the new sender's epoch.
        ws_send(
            &mut ws_b,
            "share_swap_req",
            json!({"targetShareEpoch": epoch1}),
        )
        .await;
        let req = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;
        let swap_id2 = req.payload["snapshot"]["share"]["pendingSwap"]["swapId"]
            .as_str()
            .unwrap()
            .to_owned();
        ws_send(
            &mut ws_a,
            "share_swap_decide",
            json!({"swapId": swap_id2, "decision": "approve"}),
        )
        .await;
        let _ = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;

        let (new_tx, mut new_rx) = tokio::sync::mpsc::channel(8);
        engine_a.set_encoded_video_callback(Some(Arc::new(move |packet| {
            let _ = new_tx.try_send(packet);
        })));
        // Prepare the requester exactly as the desktop command does: capture
        // and negotiate its new track before the commit, but with its local
        // sending gate still closed. The original owner must keep sending.
        engine_b
            .start_screen_video(width, height, QualityPresetId::Office1080p30)
            .await
            .expect("prepare requester video without taking ownership");
        assert!(!engine_b.push_bgra_video_frame(width, height, &bgra, origin_us));
        while video_rx.try_recv().is_ok() {}
        let mut old_frame_received = false;
        let mut old_frames_accepted = 0usize;
        let mut preparation_tick = tokio::time::interval(Duration::from_millis(33));
        let preparation_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < preparation_deadline
            && (!old_frame_received || old_frames_accepted == 0)
        {
            while let Ok(packet) = video_rx.try_recv() {
                assert_eq!(packet.share_epoch, epoch1);
                old_frame_received = true;
            }
            assert!(
                new_rx.try_recv().is_err(),
                "requester leaked an unapproved frame"
            );
            tokio::select! {
                Some(sig) = out_a.recv() => forward_signal(&mut ws_a, sig).await,
                Some(sig) = out_b.recv() => forward_signal(&mut ws_b, sig).await,
                Some(Ok(Message::Text(txt))) = ws_a.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_a, &env).await;
                    }
                }
                Some(Ok(Message::Text(txt))) = ws_b.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_b, &env).await;
                    }
                }
                _ = preparation_tick.tick() => {
                    frame_index += 1;
                    // AdaptFrame may skip a source frame for the configured
                    // 30fps cadence. Assert actual continued delivery instead
                    // of requiring every submitted frame to be encoded.
                    old_frames_accepted += usize::from(engine_a.push_bgra_video_frame(
                        width, height, &bgra, origin_us + (frame_index + 1) * 33_333,
                    ));
                    assert!(!engine_b.push_bgra_video_frame(
                        width, height, &bgra, origin_us + (frame_index + 1) * 33_333,
                    ));
                }
            }
        }
        if !old_frame_received || old_frames_accepted == 0 {
            engine_a.shutdown_all().await;
            engine_b.shutdown_all().await;
            panic!("old owner must remain visible during preparation: received={old_frame_received}, accepted={old_frames_accepted}");
        }
        ws_send(
            &mut ws_b,
            "share_swap_commit",
            json!({
                "swapId": swap_id2, "presetId": "office_1080p30",
                "sourceKind": "window", "displayWidth": width,
                "displayHeight": height, "hasAudio": false
            }),
        )
        .await;
        // The desktop signaling reader keeps forwarding RTC while waiting
        // for state_sync. Do likewise: waiting on a single message type would
        // silently discard the prepared requester's SDP/ICE negotiation.
        let mut committed_a: Option<RoomCoordSnapshot> = None;
        let mut committed_b: Option<RoomCoordSnapshot> = None;
        let ack_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < ack_deadline
            && (committed_a.is_none() || committed_b.is_none())
        {
            tokio::select! {
                Some(sig) = out_a.recv() => forward_signal(&mut ws_a, sig).await,
                Some(sig) = out_b.recv() => forward_signal(&mut ws_b, sig).await,
                Some(Ok(Message::Text(txt))) = ws_a.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        if env.msg_type == "state_sync" {
                            let snapshot: RoomCoordSnapshot = serde_json::from_value(env.payload["snapshot"].clone()).unwrap();
                            if snapshot.share.share_epoch == epoch1 + 1 && snapshot.share.sharer_peer_id.as_ref() == Some(&peer_b) {
                                engine_a.set_share_owner(snapshot.share.share_epoch, Some(&peer_b));
                                committed_a = Some(snapshot);
                            }
                        } else {
                            apply_inbound_rtc_signal(&engine_a, &env).await;
                        }
                    }
                }
                Some(Ok(Message::Text(txt))) = ws_b.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        if env.msg_type == "state_sync" {
                            let snapshot: RoomCoordSnapshot = serde_json::from_value(env.payload["snapshot"].clone()).unwrap();
                            if snapshot.share.share_epoch == epoch1 + 1 && snapshot.share.sharer_peer_id.as_ref() == Some(&peer_b) {
                                engine_b.set_share_owner(snapshot.share.share_epoch, Some(&peer_b));
                                committed_b = Some(snapshot);
                            }
                        } else {
                            apply_inbound_rtc_signal(&engine_b, &env).await;
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        let swapped = committed_a.expect("old owner must receive confirmed swap");
        assert_eq!(
            committed_b
                .expect("requester must receive confirmed swap")
                .share,
            swapped.share
        );
        let epoch2 = swapped.share.share_epoch;
        assert_eq!(epoch2, epoch1 + 1);
        assert_eq!(
            swapped.share.sharer_peer_id.as_deref(),
            Some(peer_b.as_str())
        );
        engine_a.set_share_owner(epoch2, Some(&peer_b));
        engine_b.set_share_owner(epoch2, Some(&peer_b));
        engine_a.set_local_share_allowed(true); // even a stale local enable cannot restore the old owner's authority
        assert!(!engine_a.push_bgra_video_frame(
            width,
            height,
            &bgra,
            origin_us + (frame_index + 2) * 33_333
        ));

        // Acknowledge atomically changed ownership before opening B; A's
        // stale capture is now stopped independently of the commit.
        engine_a.stop_screen_video().await.unwrap();
        assert!(engine_b.set_local_share_allowed_at_epoch(epoch2));
        // New owner can have a negotiated encoder from the prepare phase;
        // force a new IDR only after authoritative sender enable.
        engine_b.request_keyframe().await.unwrap();
        let mut got_new = false;
        let mut new_frames_accepted = 0usize;
        let mut frame_index2 = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline && !got_new {
            while let Ok(packet) = new_rx.try_recv() {
                if packet.share_epoch == epoch2
                    && packet.flags & ll_proto::VIDEO_FLAG_KEYFRAME != 0
                    && packet.codec == ll_proto::VIDEO_CODEC_H264_ANNEXB
                    && !packet.payload.is_empty()
                {
                    got_new = true;
                }
            }
            tokio::select! {
                Some(sig) = out_a.recv() => forward_signal(&mut ws_a, sig).await,
                Some(sig) = out_b.recv() => forward_signal(&mut ws_b, sig).await,
                Some(Ok(Message::Text(txt))) = ws_a.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_a, &env).await;
                    }
                }
                Some(Ok(Message::Text(txt))) = ws_b.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_b, &env).await;
                    }
                }
                _ = tick.tick() => {
                    new_frames_accepted += usize::from(engine_b.push_bgra_video_frame(width, height, &bgra, origin_us + (frame_index2 + 1) * 33_333));
                    frame_index2 += 1;
                }
            }
        }
        if !got_new {
            let tap = engine_a.video_tap_statistics();
            let stats = engine_b.collect_stats().await;
            engine_a.shutdown_all().await;
            engine_b.shutdown_all().await;
            panic!("new authoritative sharer never delivered an H264 keyframe: accepted={new_frames_accepted}, tap={tap:?}, encoder={:?}", stats.and_then(|s| s.encoder_details));
        }

        // 8. Sanitized diagnostic zero-leak check + clean room_leave
        let diag = DiagnosticReport {
            schema_version: 1,
            generated_at_utc: "2026-12-25T12:00:00Z".into(),
            app_version: "1.0.0-rc1".into(),
            commit_id: "test-commit".into(),
            os: "macos".into(),
            os_version: "15.2".into(),
            arch: "aarch64".into(),
            in_room: true,
            peer_count: 2,
            role: "sharer".into(),
            share_active: true,
            control_active: false,
            muted: true,
            mic_perm: MicPermState::Granted,
            aec_active: true,
            ns_active: true,
            agc_active: true,
            voice_processing: None,
            output_switched_count: 0,
            media: None,
            timeline: vec![DiagTimelineEntry {
                ts_offset_ms: 0,
                level: "info".into(),
                event: "e2e.verified".into(),
                code: None,
            }],
        };
        let raw_diag = serde_json::to_string_pretty(&diag).unwrap();
        let (_clean, hits) = audit_and_redact(
            &raw_diag,
            &SensitiveSecrets {
                raw_key: Some(raw_key),
                nicknames: vec!["Alice".into(), "Bob".into()],
                chat_snippets: vec!["你好 LightLive Real-Wire!".into()],
            },
        );
        assert_eq!(hits, 0);

        sess_a.leave_room();
        sess_b.leave_room();
        assert!(sess_a.chat.messages_meta().is_empty());
        assert_eq!(sess_a.local_voice.send_share_gain, 1.0);
        let _ = QualityPresetId::Office1080p30;

        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
        let _ = ws_a.close(None).await;
        let _ = ws_b.close(None).await;
    }

    #[tokio::test]
    async fn w2_m_real_wire_remote_control_guard_and_multi_viewer_isolation_smoke() {
        use ll_input::{execute_guard_action, execute_releases, MockInputInjector};
        use ll_media::MultiViewerBitrateController;
        use ll_proto::{
            ControlCoordStatus, CtrlRealtimePacket, CtrlRealtimePayload, CtrlReliableMsg,
            DisplayBounds, DisplayCoordSpace, MouseButton, SCOPE_GAMEPAD, SCOPE_KM,
        };

        let port = pick_free_port();
        let _wrangler = spawn_wrangler(port).await;

        let raw_key = generate_random_room_key();
        let derived = derive_room_keys(&raw_key).expect("derive_room_keys");
        let ws_url = format!("ws://127.0.0.1:{port}/v1/rooms/{}/ws", derived.room_id);

        let (mut ws_a, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let (mut ws_b, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

        ws_send(&mut ws_a, "hello", hello_payload("HostA")).await;
        let welcome_a = ws_recv_until_type(&mut ws_a, "welcome").await;
        let peer_a = welcome_a.payload["selfPeerId"].as_str().unwrap().to_owned();

        ws_send(&mut ws_b, "hello", hello_payload("HelperB")).await;
        let welcome_b = ws_recv_until_type(&mut ws_b, "welcome").await;
        let peer_b = welcome_b.payload["selfPeerId"].as_str().unwrap().to_owned();
        let _ = ws_recv_until_type(&mut ws_a, "state_sync").await;

        // 1. Real libwebrtc P2P + SCTP ctrl-reliable & ctrl-realtime through live DO
        let auth_key = Arc::new(derived.room_auth_key);
        let engine_a = test_engine(MediaEngineConfig {
            auth: Some(RoomMediaAuth {
                room_id: derived.room_id.clone(),
                self_peer_id: peer_a.clone(),
                room_auth_key: auth_key.clone(),
            }),
            ..Default::default()
        });
        let engine_b = test_engine(MediaEngineConfig {
            auth: Some(RoomMediaAuth {
                room_id: derived.room_id.clone(),
                self_peer_id: peer_b.clone(),
                room_auth_key: auth_key,
            }),
            ..Default::default()
        });
        let mut out_a = engine_a.take_outbound_signals().unwrap();
        let mut out_b = engine_b.take_outbound_signals().unwrap();
        let mut in_a = engine_a.take_inbound_events().unwrap();
        let mut in_b = engine_b.take_inbound_events().unwrap();

        engine_a
            .connect_peer(&peer_b, is_polite_peer(&peer_a, &peer_b))
            .await
            .unwrap();
        engine_b
            .connect_peer(&peer_a, is_polite_peer(&peer_b, &peer_a))
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            if engine_a
                .is_data_channel_open(&peer_b, "ctrl-reliable")
                .await
                && engine_b
                    .is_data_channel_open(&peer_a, "ctrl-reliable")
                    .await
                && engine_a
                    .is_data_channel_open(&peer_b, "ctrl-realtime")
                    .await
                && engine_b
                    .is_data_channel_open(&peer_a, "ctrl-realtime")
                    .await
            {
                break;
            }
            tokio::select! {
                Some(sig) = out_a.recv() => { forward_signal(&mut ws_a, sig).await; }
                Some(sig) = out_b.recv() => { forward_signal(&mut ws_b, sig).await; }
                Some(Ok(Message::Text(txt))) = ws_a.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_a, &env).await;
                    }
                }
                Some(Ok(Message::Text(txt))) = ws_b.next() => {
                    if let Ok(env) = serde_json::from_str::<WsEnvelope<Value>>(&txt) {
                        apply_inbound_rtc_signal(&engine_b, &env).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        assert!(
            engine_b
                .is_data_channel_open(&peer_a, "ctrl-reliable")
                .await
        );

        // 2. L1 -> L3 direct upgrade via live DO + anti-escalation check
        ws_send(
            &mut ws_b,
            "ctrl_req",
            json!({ "targetPeerId": peer_a, "requestedScope": SCOPE_KM }),
        )
        .await;
        let sync_req = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;
        let req_id = sync_req.payload["snapshot"]["control"]["pendingRequest"]["requestId"]
            .as_str()
            .unwrap()
            .to_owned();

        // Attempt privilege escalation (KM | GAMEPAD > KM) -> DO MUST reject!
        ws_send(
            &mut ws_a,
            "ctrl_decide",
            json!({
                "requestId": req_id,
                "decision": "approve",
                "grantedScope": SCOPE_KM | SCOPE_GAMEPAD,
                "sharePayload": {
                    "presetId": "high_1440p60",
                    "sourceKind": "display",
                    "sourceDisplayId": "D1",
                    "displayWidth": 2560,
                    "displayHeight": 1440,
                    "hasAudio": false
                }
            }),
        )
        .await;
        let esc_err = ws_recv_until_type(&mut ws_a, "error").await;
        assert_eq!(esc_err.payload["code"], "LL_E_CTRL_PRIVILEGE_ESCALATION");

        // Approve cleanly with SCOPE_KM + full display sharePayload (L1 -> L3 atomic!)
        ws_send(
            &mut ws_a,
            "ctrl_decide",
            json!({
                "requestId": req_id,
                "decision": "approve",
                "grantedScope": SCOPE_KM,
                "sharePayload": {
                    "presetId": "high_1440p60",
                    "sourceKind": "display",
                    "sourceDisplayId": "D1",
                    "displayWidth": 2560,
                    "displayHeight": 1440,
                    "hasAudio": false
                }
            }),
        )
        .await;
        let sync_l3 = ws_recv_until_type(&mut ws_a, "state_sync").await;
        let _ = ws_recv_until_type(&mut ws_b, "state_sync").await;
        let snap_l3: RoomCoordSnapshot =
            serde_json::from_value(sync_l3.payload["snapshot"].clone()).unwrap();
        assert_eq!(snap_l3.share.status, ShareCoordStatus::Active);
        assert_eq!(snap_l3.control.status, ControlCoordStatus::Active);

        // 3. Activate Host RemoteGuard + 34px pill + MockInputInjector and send real SCTP inputs!
        let mut sess_a = RoomSession::new();
        sess_a.begin_join("••••-••••".into(), "ll-img://localhost/n".into());
        sess_a.on_welcome(peer_a.clone(), snap_l3.clone());
        let display = DisplayBounds {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        // 34px pill at top-center of negative-coord monitor
        sess_a.guard.update_pill_rect(Some(DisplayBounds {
            x: -1460,
            y: 0,
            width: 360,
            height: 34,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }));
        sess_a.guard.set_hotkey_registered(true);
        let (ep, _) = sess_a
            .guard
            .activate(peer_b.clone(), SCOPE_KM, SCOPE_KM, Some(display), 10_000)
            .unwrap();

        // Helper B sends: (a) click inside pill (must be blocked!), (b) KeyW down, (c) ABS_MOVE + PING
        engine_b
            .send_ctrl_reliable(
                &peer_a,
                &CtrlReliableMsg::MouseBtn {
                    control_epoch: ep,
                    seq: 1,
                    down: true,
                    button: MouseButton::Left,
                    x_norm: 0.5,
                    y_norm: 10.0 / 1439.0,
                },
            )
            .await
            .unwrap();
        engine_b
            .send_ctrl_reliable(
                &peer_a,
                &CtrlReliableMsg::Key {
                    control_epoch: ep,
                    seq: 2,
                    down: true,
                    code: "KeyW".into(),
                    repeat: false,
                    smart_cross_os_map: false,
                },
            )
            .await
            .unwrap();
        engine_b
            .send_ctrl_realtime(
                &peer_a,
                &CtrlRealtimePacket {
                    flags: 0,
                    control_epoch: ep,
                    seq: 1,
                    payload: CtrlRealtimePayload::Ping { sent_ts_ms: 10_100 },
                },
            )
            .await
            .unwrap();

        let injector = MockInputInjector::new(ll_proto::Platform::Windows);
        let mut saw_key = false;
        let mut saw_ping = false;
        let ctrl_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while (!saw_key || !saw_ping) && tokio::time::Instant::now() < ctrl_deadline {
            if let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_millis(400), in_a.recv()).await
            {
                match ev {
                    InboundMediaEvent::CtrlReliable { peer_id, msg } => {
                        if let Some(action) = sess_a.guard.handle_reliable(&peer_id, &msg, 10_150) {
                            execute_guard_action(&injector, &action).unwrap();
                            if matches!(action, ll_room::GuardAction::Key { .. }) {
                                saw_key = true;
                            }
                        }
                    }
                    InboundMediaEvent::CtrlRealtime { peer_id, packet } => {
                        if let Some(action) =
                            sess_a.guard.handle_realtime(&peer_id, &packet, 10_200)
                        {
                            if matches!(action, ll_room::GuardAction::Pong { .. }) {
                                saw_ping = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_key, "KeyW down must arrive over SCTP ctrl-reliable");
        assert!(saw_ping, "PING must arrive over SCTP ctrl-realtime");
        // Pill click must have been 100% blocked (0 mouse buttons held!)
        assert_eq!(injector.held_button_count(), 0);
        assert!(injector.held_keys().iter().any(|k| k == "KeyW"));

        // Measure the exact native control channel, not ICE candidate RTT and
        // not a fabricated pixel-feedback metric. The host guard must actually
        // authorize and echo each ping, and the controller must receive that
        // exact epoch/sequence/timestamp over SCTP. No OS input is injected.
        const RTT_ATTEMPTS: u32 = 16;
        let probe_started = std::time::Instant::now();
        let mut rtt_ms = Vec::new();
        for seq in 2..2 + RTT_ATTEMPTS {
            let started = std::time::Instant::now();
            let sent_ts_ms = 10_200u32.saturating_add(seq);
            let ping = CtrlRealtimePacket {
                flags: 0,
                control_epoch: ep,
                seq,
                payload: CtrlRealtimePayload::Ping { sent_ts_ms },
            };
            let result = tokio::time::timeout(Duration::from_millis(500), async {
                engine_b.send_ctrl_realtime(&peer_a, &ping).await.unwrap();
                loop {
                    let event = in_a.recv().await.expect("host control lane closed");
                    if let InboundMediaEvent::CtrlRealtime { peer_id, packet } = event {
                        if peer_id != peer_b || packet != ping {
                            continue;
                        }
                        let now = 10_200 + probe_started.elapsed().as_millis() as u64;
                        match sess_a.guard.handle_realtime(&peer_id, &packet, now) {
                            Some(ll_room::GuardAction::Pong {
                                control_epoch,
                                seq,
                                sent_ts_ms,
                            }) => {
                                engine_a
                                    .send_ctrl_realtime(
                                        &peer_b,
                                        &CtrlRealtimePacket {
                                            flags: 0,
                                            control_epoch,
                                            seq,
                                            payload: CtrlRealtimePayload::Pong { sent_ts_ms },
                                        },
                                    )
                                    .await
                                    .unwrap();
                                break;
                            }
                            _ => panic!("current authorized control ping was not acknowledged"),
                        }
                    }
                }
                loop {
                    let event = in_b.recv().await.expect("controller lane closed");
                    if let InboundMediaEvent::CtrlRealtime { peer_id, packet } = event {
                        if peer_id == peer_a
                            && packet.control_epoch == ep
                            && packet.seq == seq
                            && packet.payload == (CtrlRealtimePayload::Pong { sent_ts_ms })
                        {
                            break;
                        }
                    }
                }
            })
            .await;
            if result.is_ok() {
                rtt_ms.push(started.elapsed().as_secs_f64() * 1_000.0);
            }
        }
        // Unreliable SCTP may drop an individual ping, even on a runner. Fail
        // for loss of useful control connectivity, not an arbitrary time target.
        assert!(
            rtt_ms.len() >= 12,
            "control loopback replies: {}/{}",
            rtt_ms.len(),
            RTT_ATTEMPTS
        );
        rtt_ms.sort_by(f64::total_cmp);
        let percentile =
            |p: f64| rtt_ms[((rtt_ms.len() as f64 * p).ceil() as usize).saturating_sub(1)];
        let rtt_report = json!({
            "scope": "same-machine native SCTP + RemoteGuard roundtrip; no physical input or video feedback",
            "attempted": RTT_ATTEMPTS, "received": rtt_ms.len(),
            "lossPct": (1.0 - rtt_ms.len() as f64 / f64::from(RTT_ATTEMPTS)) * 100.0,
            "p50Ms": percentile(0.5), "p95Ms": percentile(0.95), "p99Ms": percentile(0.99),
        });
        eprintln!("RTC_CONTROL_LOOPBACK: {rtt_report}");
        if let Some(dir) = std::env::var_os("LL_WEBRTC_PROBE_DIR") {
            std::fs::write(
                PathBuf::from(dir).join("ll_control_loopback_rtt.json"),
                serde_json::to_string_pretty(&rtt_report).unwrap(),
            )
            .expect("write control RTT diagnostics");
        }

        // Global emergency hotkey releases KeyW (0 stuck keys) & raises persistent red banner!
        let releases = sess_a.on_emergency_hotkey();
        assert!(execute_releases(&injector, &releases).is_empty());
        assert!(injector.held_keys().is_empty());
        assert!(sess_a.local_control.emergency_still_sharing_banner);

        // 4. Multi-viewer 8% packet loss isolation check
        let mut bw = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        bw.register_viewer("viewerA".into());
        bw.register_viewer("viewerB".into());
        bw.set_viewer_receiver_cap_kbps(&"viewerB".to_owned(), Some(2000));
        let allocs = bw.evaluate(
            20_000,
            &[
                ("viewerA".to_owned(), 0.1, 18),
                ("viewerB".to_owned(), 8.5, 160),
            ],
        );
        let a = allocs.iter().find(|x| x.peer_id == "viewerA").unwrap();
        let b = allocs.iter().find(|x| x.peer_id == "viewerB").unwrap();
        assert_eq!(a.target_bitrate_kbps, 10_000);
        assert_eq!(a.quality_state, "stable");
        assert!(b.target_bitrate_kbps <= 2000);
        assert_eq!(b.quality_state, "degraded");

        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
        let _ = ws_a.close(None).await;
        let _ = ws_b.close(None).await;
    }

    #[tokio::test]
    async fn w3_m_real_wire_v3_features_smoke() {
        use ll_input::{
            apply_watchdog_frames, decode_gamepad_frame, encode_gamepad_frame, gamepad_buttons,
            GamepadFrameDecision, GamepadInjector, GamepadSlotManager, GamepadStateFrame,
            GamepadWatchdog, MockGamepadInjector, DEFAULT_RADIAL_DEADZONE,
        };
        use ll_media::{
            FileTransferControlMsg, FileTransferSession, InboundFileOffer, InboundTransferState,
            OutboundFileOptions, PingProbeControl, PingProbePacket, PingProbeSession,
            PingProbeState,
        };
        use ll_proto::{ShareSourceKind, SCOPE_GAMEPAD};
        use ll_updater::{
            CrashConsentChoice, CrashReportStore, CrashUploadDecision, DEFAULT_R2_PUBLIC_BASE_URL,
            DEFAULT_UPDATE_PUBKEY, DEFAULT_UPDATE_PUBKEY_PEM,
        };

        let port = pick_free_port();
        let _wrangler = spawn_wrangler(port).await;

        let raw_key = generate_random_room_key();
        let derived = derive_room_keys(&raw_key).expect("derive_room_keys");
        let ws_url = format!("ws://127.0.0.1:{port}/v1/rooms/{}/ws", derived.room_id);

        // ------------------------------------------------------------------
        // 1. One-Time Invite & Zero-Leakage Entry Approval over real Wrangler
        // ------------------------------------------------------------------
        let (mut ws_host, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        ws_send(&mut ws_host, "hello", hello_payload("HostAlice")).await;
        let _welcome_host = ws_recv_until_type(&mut ws_host, "welcome").await;

        // Enable room entry approval & create one-time invite
        ws_send(
            &mut ws_host,
            "room_approval_config",
            json!({ "enabled": true }),
        )
        .await;
        let _ = ws_recv_until_type(&mut ws_host, "invite_state").await;

        ws_send(
            &mut ws_host,
            "invite_create",
            json!({ "ttlSec": 600, "maxUses": 1, "requireApproval": true }),
        )
        .await;
        let inv_state = ws_recv_until_type(&mut ws_host, "invite_state").await;
        let code = inv_state.payload["invites"][0]["code"]
            .as_str()
            .expect("invite code")
            .to_owned();

        // Guest connects with valid one-time invite -> enters waiting lobby
        let (mut ws_guest, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let mut guest_hello = hello_payload("GuestBob");
        guest_hello["inviteCode"] = json!(code);
        ws_send(&mut ws_guest, "hello", guest_hello).await;

        let waiting = ws_recv_until_type(&mut ws_guest, "entry_waiting").await;
        let request_id = waiting.payload["requestId"]
            .as_str()
            .expect("requestId")
            .to_owned();

        let entry_req = ws_recv_until_type(&mut ws_host, "entry_request").await;
        assert_eq!(entry_req.payload["requestId"], request_id);

        // Host toggles voice while Guest is waiting -> Guest MUST receive ZERO state_sync!
        ws_send(&mut ws_host, "voice_state", json!({ "muted": false })).await;
        let _ = ws_recv_until_type(&mut ws_host, "state_sync").await;
        let leaked = tokio::time::timeout(Duration::from_millis(250), ws_guest.next()).await;
        assert!(
            leaked.is_err(),
            "waiting guest must receive zero room state_sync / audio / video before approval"
        );

        // Host approves -> Guest promoted & receives welcome; invite consumed
        ws_send(
            &mut ws_host,
            "entry_decide",
            json!({ "requestId": request_id, "decision": "approve" }),
        )
        .await;
        let guest_welcome = ws_recv_until_type(&mut ws_guest, "welcome").await;
        let guest_snap: RoomCoordSnapshot =
            serde_json::from_value(guest_welcome.payload["snapshot"].clone()).unwrap();
        assert_eq!(guest_snap.peers.len(), 2);

        // 2nd guest trying to reuse exhausted one-time invite MUST be rejected!
        let (mut ws_replay, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let mut replay_hello = hello_payload("ReplayEve");
        replay_hello["inviteCode"] = json!(code);
        ws_send(&mut ws_replay, "hello", replay_hello).await;
        let replay_err = ws_recv_until_type(&mut ws_replay, "error").await;
        assert_eq!(replay_err.payload["code"], "LL_E_INVALID_STATE");
        let _ = ws_replay.close(None).await;

        // ------------------------------------------------------------------
        // 2. 4-Slot Gamepad-Only (Window Share Allowed) + 250ms/500ms Watchdog
        // ------------------------------------------------------------------
        let mut gp_mgr = GamepadSlotManager::new();
        gp_mgr
            .configure_session(1, SCOPE_GAMEPAD, ShareSourceKind::Window)
            .expect("gamepad-only scope must allow window sharing");
        assert!(!gp_mgr.grabs_host_keyboard_mouse());
        let slot0 = gp_mgr.assign_slot_at("peer-b", None, 1_000).unwrap();
        let slot1 = gp_mgr.assign_slot_at("peer-c", None, 1_000).unwrap();
        assert_eq!((slot0, slot1), (0, 1));

        let gp_inj = MockGamepadInjector::new();
        gp_inj.plug_in(slot0).unwrap();
        let mut gp_wd = GamepadWatchdog::new();
        let raw_gp = GamepadStateFrame {
            slot: slot0,
            seq: 1,
            buttons: gamepad_buttons::A,
            lx: 24_000,
            ly: -16_000,
            rx: 0,
            ry: 0,
            lt: 200,
            rt: 0,
        };
        let decoded_gp = decode_gamepad_frame(&encode_gamepad_frame(&raw_gp).unwrap())
            .unwrap()
            .with_deadzone(DEFAULT_RADIAL_DEADZONE);
        match gp_mgr.accept_frame("peer-b", 1, decoded_gp, 1_050) {
            GamepadFrameDecision::Accepted(frame) => {
                gp_wd.on_frame(frame, 1_050);
                gp_inj.submit_report(&frame).unwrap();
            }
            other => panic!("unexpected gamepad decision: {other:?}"),
        }
        // After 250 ms idle -> axes/triggers centered; after 500 ms -> buttons released
        let centered = gp_wd.tick(1_300);
        assert!(apply_watchdog_frames(&gp_inj, &centered).is_empty());
        assert!(!gp_inj
            .latest_frame(slot0)
            .unwrap()
            .has_active_axes_or_triggers());
        let released = gp_wd.tick(1_550);
        assert!(apply_watchdog_frames(&gp_inj, &released).is_empty());
        assert!(gp_inj.latest_frame(slot0).unwrap().is_neutral());

        // ------------------------------------------------------------------
        // 3. Mutual Opt-In <=10MB File Transfer + F8 Ping Probe Instant Stop
        // ------------------------------------------------------------------
        let mut ft_a = FileTransferSession::new().with_non_image_only_inbound(true);
        let mut ft_b = FileTransferSession::new().with_non_image_only_inbound(true);
        let payload_bytes = vec![0x5Au8; 40 * 1024];

        // Rejected before mutual opt-in
        assert!(ft_a
            .prepare_outbound_file(
                "peer-b",
                r"C:\Users\AliceSecret\Desktop\boss-save.sav",
                &payload_bytes,
                OutboundFileOptions::default(),
            )
            .is_err());

        // Enable both sides -> sender path stripped -> chunked -> SHA-256 verified -> ManualSaveRequired
        let _ = ft_a.set_local_enabled("peer-b", true);
        ft_a.apply_remote_opt_in("peer-b", true);
        let _ = ft_b.set_local_enabled("peer-a", true);
        ft_b.apply_remote_opt_in("peer-a", true);

        let prepared = ft_a
            .prepare_outbound_file(
                "peer-b",
                r"C:\Users\AliceSecret\Desktop\boss-save.sav",
                &payload_bytes,
                OutboundFileOptions::default(),
            )
            .unwrap();
        assert_eq!(prepared.sanitized_name, "boss-save.sav");
        assert!(!prepared.requires_manual_warning);

        if let FileTransferControlMsg::Offer {
            transfer_id,
            file_name,
            byte_len,
            total_chunks,
            sha256,
            mime,
            requires_manual_warning,
        } = prepared.offer_msg
        {
            ft_b.receive_offer(
                "peer-a",
                InboundFileOffer {
                    transfer_id: transfer_id.clone(),
                    file_name,
                    byte_len,
                    total_chunks,
                    sha256,
                    mime,
                    requires_manual_warning,
                },
                1_000,
            )
            .unwrap();
            ft_b.accept_offer("peer-a", &transfer_id, 1_010).unwrap();
            for (idx, chunk) in prepared.chunks.iter().enumerate() {
                let summary = ft_b
                    .push_chunk("peer-a", chunk, 1_020 + idx as u64)
                    .unwrap();
                if idx + 1 == prepared.chunks.len() {
                    assert_eq!(summary.state, InboundTransferState::ManualSaveRequired);
                }
            }
            let saved = ft_b
                .take_completed_for_manual_save("peer-a", &transfer_id)
                .expect("manual save buffer ready");
            assert_eq!(saved.bytes, payload_bytes);
        } else {
            panic!("expected Offer message");
        }

        // F8 Ping Probe mutual consent & instant disconnect
        let mut pp_a = PingProbeSession::new();
        let mut pp_b = PingProbeSession::new();
        let _ = pp_a.request_probe("peer-b", 2_000).unwrap();
        pp_b.receive_request("peer-a", 2_000).unwrap();
        let _ = pp_b.accept_incoming("peer-a", 77, 2_010).unwrap();
        pp_a.handle_accept("peer-b", 77, 2_020).unwrap();

        let ping_pkt = pp_a.next_ping_packet(100_000).unwrap();
        let ping_wire = ping_pkt.encode();
        let pong_pkt = pp_b
            .handle_probe_packet(PingProbePacket::decode(&ping_wire).unwrap(), 112_000)
            .unwrap()
            .expect("pong");
        let pong_wire = pong_pkt.encode();
        let _ = pp_a
            .handle_probe_packet(PingProbePacket::decode(&pong_wire).unwrap(), 124_000)
            .unwrap();
        assert!(pp_a.stats().current_rtt_ms >= 23.0);

        // Press F8 -> immediate Idle & session_id=77 permanently revoked
        assert_eq!(pp_a.disconnect(), PingProbeControl::Stop { session_id: 77 });
        assert_eq!(pp_a.state(), &PingProbeState::Idle);
        let stale = PingProbePacket {
            session_id: 77,
            seq: 99,
            sent_at_us: 130_000,
            is_pong: 1,
        };
        assert!(pp_a.handle_probe_packet(stale, 140_000).is_err());

        // ------------------------------------------------------------------
        // 4. Updater Real Production Key + R2 Base URL + Sanitized Crash Opt-In
        // ------------------------------------------------------------------
        assert_eq!(
            DEFAULT_R2_PUBLIC_BASE_URL,
            "https://pub-b3c2469a773a464f8973139d76cfa2cb.r2.dev"
        );
        assert!(DEFAULT_UPDATE_PUBKEY_PEM.contains("MCowBQYDK2VwAyEA6Xd3b0cT9DMz"));
        assert_eq!(DEFAULT_UPDATE_PUBKEY[0], 0xe9);
        assert_eq!(DEFAULT_UPDATE_PUBKEY[31], 0xb0);

        let crash_path =
            std::env::temp_dir().join(format!("ll-e2e-crash-{}.json", std::process::id()));
        let crash_store = CrashReportStore::new(crash_path.clone());
        assert_eq!(
            crash_store.consent().unwrap(),
            CrashConsentChoice::AskEveryTime
        );
        let rec = crash_store
            .record_sanitized(
                "3.0.0",
                "macos",
                "/Users/alice/src/main.rs:42",
                "panic roomKey=ABCD-EFGH-JKLM-2345 ip=203.0.113.9",
                &["0: ll_media::peer::connect".to_owned()],
                5_000,
            )
            .unwrap();
        assert!(!rec.panic_location.contains("alice"));
        assert!(!rec.sanitized_message.contains("ABCD-EFGH-JKLM-2345"));
        assert!(!rec.sanitized_message.contains("203.0.113.9"));
        assert!(crash_store
            .prepare_upload_payload(&rec.id, CrashUploadDecision::Deny)
            .unwrap()
            .is_none());
        let _ = std::fs::remove_file(&crash_path);

        let _ = ws_host.close(None).await;
        let _ = ws_guest.close(None).await;
    }
}
