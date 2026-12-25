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
        let persist_dir = std::env::temp_dir().join(format!(
            "ll-wrangler-smoke-{}-{port}",
            std::process::id()
        ));

        let child = Command::new("pnpm")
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

    type WsStream =
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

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
                    sdp_mline_index: env.payload["data"]["sdpMlineIndex"]
                        .as_i64()
                        .unwrap_or(0) as i32,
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

        // 2. Connect Client A & Client B via real WebSocket to RoomCoordinatorDO
        let ws_url = format!("ws://127.0.0.1:{port}/v1/rooms/{}/ws", derived.room_id);
        let (mut ws_a, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let (mut ws_b, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

        ws_send(&mut ws_a, "hello", hello_payload("Alice")).await;
        let welcome_a = ws_recv_until_type(&mut ws_a, "welcome").await;
        let peer_a = welcome_a.payload["selfPeerId"].as_str().unwrap().to_owned();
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
        let engine_a = MediaEngine::new(MediaEngineConfig {
            auth: Some(RoomMediaAuth {
                room_id: derived.room_id.clone(),
                self_peer_id: peer_a.clone(),
                room_auth_key: auth_key.clone(),
            }),
            ..Default::default()
        });
        let engine_b = MediaEngine::new(MediaEngineConfig {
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
            .send_chat_text(std::slice::from_ref(&peer_b), &text_id, "你好 LightLive Real-Wire!")
            .await
            .expect("send SCTP chat text");

        let img_id = uuid::Uuid::now_v7().to_string();
        let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fake_png.extend(vec![0x5Au8; 40 * 1024]);
        engine_a
            .send_chat_image(std::slice::from_ref(&peer_b), &img_id, "image/png", &fake_png)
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

        // 8. Sanitized diagnostic zero-leak check + clean room_leave
        let diag = DiagnosticReport {
            schema_version: 1,
            generated_at_utc: "2026-12-25T12:00:00Z".into(),
            app_version: "1.0.0-rc1".into(),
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
        let engine_a = MediaEngine::new(MediaEngineConfig {
            auth: Some(RoomMediaAuth {
                room_id: derived.room_id.clone(),
                self_peer_id: peer_a.clone(),
                room_auth_key: auth_key.clone(),
            }),
            ..Default::default()
        });
        let engine_b = MediaEngine::new(MediaEngineConfig {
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
            if engine_a.is_data_channel_open(&peer_b, "ctrl-reliable").await
                && engine_b.is_data_channel_open(&peer_a, "ctrl-reliable").await
                && engine_a.is_data_channel_open(&peer_b, "ctrl-realtime").await
                && engine_b.is_data_channel_open(&peer_a, "ctrl-realtime").await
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
        assert!(engine_b.is_data_channel_open(&peer_a, "ctrl-reliable").await);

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
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(400), in_a.recv()).await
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
}
