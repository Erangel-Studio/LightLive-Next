#[cfg(test)]
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone)]
pub struct CapturedEncodedFrame {
    pub codec: u8,
    pub is_keyframe: bool,
    pub width: u16,
    pub height: u16,
    pub timestamp_us: u64,
    pub payload: Vec<u8>,
}

#[cfg(test)]
static CAPTURED: OnceLock<Mutex<Vec<CapturedEncodedFrame>>> = OnceLock::new();

#[cfg(test)]
fn on_tapped_frame(
    codec: u8,
    is_keyframe: bool,
    width: u16,
    height: u16,
    timestamp_us: u64,
    payload: &[u8],
) {
    let store = CAPTURED.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = store.lock() {
        if guard.len() < 30 {
            guard.push(CapturedEncodedFrame {
                codec,
                is_keyframe,
                width,
                height,
                timestamp_us,
                payload: payload.to_vec(),
            });
        }
    }
}

/// Extract Annex-B NAL units (start code 00 00 01 or 00 00 00 01) and parse
/// the RFC 6381 `avc1.PPCCLL` codec string from the first H.264 SPS (NAL type 7).
pub fn parse_h264_sps_codec_string(annex_b: &[u8]) -> Option<String> {
    let mut i = 0usize;
    while i + 4 < annex_b.len() {
        let start_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if i + 5 < annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };

        let nal_start = i + start_len;
        if nal_start + 4 <= annex_b.len() {
            let nal_type = annex_b[nal_start] & 0x1F;
            if nal_type == 7 {
                let profile_idc = annex_b[nal_start + 1];
                let constraint = annex_b[nal_start + 2];
                let level_idc = annex_b[nal_start + 3];
                return Some(format!(
                    "avc1.{profile_idc:02x}{constraint:02x}{level_idc:02x}"
                ));
            }
        }
        i = nal_start;
    }
    None
}

pub fn list_h264_nal_types(annex_b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 3 < annex_b.len() {
        let start_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if i + 4 < annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nal_start = i + start_len;
        if nal_start < annex_b.len() {
            out.push(annex_b[nal_start] & 0x1F);
        }
        i = nal_start;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use libwebrtc::media_stream_track::MediaStreamTrack;
    use libwebrtc::peer_connection::{AnswerOptions, OfferOptions};
    use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
    use libwebrtc::peer_connection_factory::{PeerConnectionFactory, RtcConfiguration};
    use libwebrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};
    use libwebrtc::video_source::native::NativeVideoSource;
    use libwebrtc::video_source::VideoResolution;
    use libwebrtc::MediaType;

    #[tokio::test]
    async fn w0_1_libwebrtc_h264_annexb_passthrough_loopback() {
        webrtc_sys::encoded_decoder_tap::ffi::set_encoded_video_tap(true, on_tapped_frame);
        assert!(webrtc_sys::encoded_decoder_tap::ffi::is_encoded_video_tap_enabled());

        let factory = PeerConnectionFactory::with_zero_playout_delay();

        // Verify receiver capabilities advertise H264 via PassthroughTapVideoDecoder
        let recv_caps = factory.get_rtp_receiver_capabilities(MediaType::Video);
        let has_h264 = recv_caps
            .codecs
            .iter()
            .any(|c| c.mime_type.eq_ignore_ascii_case("video/H264"));
        assert!(
            has_h264,
            "Receiver capabilities must advertise video/H264: {:?}",
            recv_caps.codecs
        );

        let sender_pc = factory
            .create_peer_connection(RtcConfiguration::default())
            .expect("create sender pc");
        let receiver_pc = factory
            .create_peer_connection(RtcConfiguration::default())
            .expect("create receiver pc");

        // Wire bidirectional ICE candidate exchange in loopback
        let (s_ice_tx, mut s_ice_rx) = tokio::sync::mpsc::unbounded_channel();
        let (r_ice_tx, mut r_ice_rx) = tokio::sync::mpsc::unbounded_channel();

        sender_pc.on_ice_candidate(Some(Box::new(move |cand| {
            let _ = s_ice_tx.send(cand);
        })));
        receiver_pc.on_ice_candidate(Some(Box::new(move |cand| {
            let _ = r_ice_tx.send(cand);
        })));

        let r_pc_for_ice = receiver_pc.clone();
        let ice_s2r = tokio::spawn(async move {
            while let Some(c) = s_ice_rx.recv().await {
                let _ = r_pc_for_ice.add_ice_candidate(c).await;
            }
        });
        let s_pc_for_ice = sender_pc.clone();
        let ice_r2s = tokio::spawn(async move {
            while let Some(c) = r_ice_rx.recv().await {
                let _ = s_pc_for_ice.add_ice_candidate(c).await;
            }
        });

        // Create video source & prefer H264 on sender transceiver
        let width = 640u32;
        let height = 360u32;
        let source = NativeVideoSource::new(VideoResolution { width, height }, true);
        let track = factory.create_video_track("screen-probe", source.clone());
        let _sender = sender_pc
            .add_track(MediaStreamTrack::Video(track), &["stream0"])
            .expect("add video track");

        // Prefer H264 codec in SDP negotiation
        let sender_caps = factory.get_rtp_sender_capabilities(MediaType::Video);
        let h264_codecs: Vec<_> = sender_caps
            .codecs
            .into_iter()
            .filter(|c| c.mime_type.eq_ignore_ascii_case("video/H264"))
            .collect();
        assert!(!h264_codecs.is_empty(), "Sender must have H264 encoder");
        for tr in sender_pc.transceivers() {
            tr.set_codec_preferences(h264_codecs.clone())
                .expect("set_codec_preferences H264");
        }

        // Negotiate Offer / Answer
        let offer = sender_pc
            .create_offer(OfferOptions::default())
            .await
            .expect("create_offer");
        assert!(
            offer.to_string().contains("H264"),
            "Offer SDP should negotiate H264"
        );
        sender_pc
            .set_local_description(offer.clone())
            .await
            .expect("sender set_local_description");
        receiver_pc
            .set_remote_description(offer)
            .await
            .expect("receiver set_remote_description");

        let answer = receiver_pc
            .create_answer(AnswerOptions::default())
            .await
            .expect("create_answer");
        assert!(
            answer.to_string().contains("H264"),
            "Answer SDP should accept H264"
        );
        receiver_pc
            .set_local_description(answer.clone())
            .await
            .expect("receiver set_local_description");
        sender_pc
            .set_remote_description(answer)
            .await
            .expect("sender set_remote_description");

        // Pump synthetic I420 frames until PassthroughTapVideoDecoder receives H.264 Annex-B keyframe
        let mut i420 = I420Buffer::new(width, height);
        let (y, u, v) = i420.data_mut();
        y.fill(128);
        u.fill(90);
        v.fill(180);

        let mut got_keyframe = None;
        for step in 0..80u64 {
            let frame = VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: (step as i64 + 1) * 33_333,
                buffer: &i420,
                frame_metadata: None,
            };
            source.capture_frame(&frame);
            tokio::time::sleep(Duration::from_millis(50)).await;

            if let Some(store) = CAPTURED.get() {
                let guard = store.lock().unwrap();
                if let Some(kf) = guard.iter().find(|f| f.is_keyframe && f.codec == 1) {
                    got_keyframe = Some(kf.clone());
                    break;
                }
            }
        }

        let kf =
            got_keyframe.expect("Did not receive tapped H.264 Annex-B keyframe within timeout");
        let nals = list_h264_nal_types(&kf.payload);
        let codec_str = parse_h264_sps_codec_string(&kf.payload)
            .expect("Tapped H.264 keyframe must include inline SPS for WebCodecs avc1.PPCCLL");

        println!(
            "W0-1 PASS: codec={} ({codec_str}) {}x{} bytes={} nals={:?}",
            kf.codec,
            kf.width,
            kf.height,
            kf.payload.len(),
            nals
        );

        assert_eq!(kf.codec, 1);
        assert!(nals.contains(&7), "Missing SPS NAL (7): {nals:?}");
        assert!(nals.contains(&8), "Missing PPS NAL (8): {nals:?}");
        assert!(nals.contains(&5), "Missing IDR NAL (5): {nals:?}");
        assert!(
            codec_str.starts_with("avc1."),
            "Bad codec string: {codec_str}"
        );

        // Persist captured keyframe for WebCodecs VideoDecoder headless verification
        let tmp_dir = std::env::var_os("LL_WEBRTC_PROBE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        std::fs::write(tmp_dir.join("ll_w0_1_h264_keyframe.bin"), &kf.payload)
            .expect("write keyframe bin");
        std::fs::write(tmp_dir.join("ll_w0_1_codec.txt"), &codec_str).expect("write codec txt");

        ice_s2r.abort();
        ice_r2s.abort();
        sender_pc.close();
        receiver_pc.close();
        webrtc_sys::encoded_decoder_tap::ffi::clear_encoded_video_tap();
    }
}
