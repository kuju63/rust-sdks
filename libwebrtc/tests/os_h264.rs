// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! H.264 must come from the OS (VideoToolbox / Media Foundation) and from
//! nowhere else. Sends H.264 between two in-process peer connections, so no
//! server is needed. LK_CUSTOM_WEBRTC must point at a libwebrtc built with
//! rtc_use_h264=false (webrtc-sys/libwebrtc/build_*).
#![cfg(any(target_os = "macos", windows))]

use std::time::Duration;

use libwebrtc::{
    peer_connection_factory::native::PeerConnectionFactoryExt,
    prelude::*,
    rtp_sender::VideoEncoderBackend,
    stats::RtcStats,
    video_source::{native::NativeVideoSource, VideoResolution},
    video_stream::native::NativeVideoStream,
};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

struct Outcome {
    encoder: String,
    encoder_power_efficient: bool,
    decoder: String,
    encoded: u32,
    decoded: u32,
    received: usize,
    size: (u32, u32),
    luma_error: f64,
}

/// A fixed gradient on the left three quarters and a moving bar on the right.
fn draw(buffer: &mut I420Buffer, width: u32, height: u32, tick: u32) {
    let stride = buffer.strides().0 as usize;
    let (y, u, v) = buffer.data_mut();
    for row in 0..height as usize {
        for col in 0..width as usize {
            y[row * stride + col] = if col < (width * 3 / 4) as usize {
                fixed_luma(col, row, width, height)
            } else if (row as u32 / 40 + tick / 4) % 2 == 0 {
                200
            } else {
                60
            };
        }
    }
    u.fill(110);
    v.fill(150);
}

fn fixed_luma(col: usize, row: usize, width: u32, height: u32) -> u8 {
    (32 + col * 120 / width as usize + row * 70 / height as usize) as u8
}

async fn send_h264(backend: VideoEncoderBackend, width: u32, height: u32) -> Outcome {
    let factory = PeerConnectionFactory::default();
    // Host candidates only: both ends live in this process.
    let config = RtcConfiguration::default();
    let sender_pc = factory.create_peer_connection(config.clone()).unwrap();
    let receiver_pc = factory.create_peer_connection(config).unwrap();
    // Without this the estimate starts near 300 kbps and frames are dropped.
    if std::env::var("LK_TEST_DEFAULT_BITRATE").is_err() {
        sender_pc
            .set_bitrate(BitrateSettings {
                min_bitrate_bps: Some(1_000_000),
                start_bitrate_bps: Some(4_000_000),
                max_bitrate_bps: Some(8_000_000),
            })
            .unwrap();
    }

    let (to_receiver, mut for_receiver) = mpsc::unbounded_channel::<IceCandidate>();
    let (to_sender, mut for_sender) = mpsc::unbounded_channel::<IceCandidate>();
    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    sender_pc.on_ice_candidate(Some(Box::new(move |c| drop(to_receiver.send(c)))));
    receiver_pc.on_ice_candidate(Some(Box::new(move |c| drop(to_sender.send(c)))));
    receiver_pc.on_track(Some(Box::new(move |e| drop(track_tx.send(e)))));

    let source = NativeVideoSource::new(VideoResolution { width, height }, true);
    let track = factory.create_video_track("screen", source.clone());
    let init = RtpTransceiverInit {
        direction: RtpTransceiverDirection::SendOnly,
        stream_ids: vec!["s".into()],
        send_encodings: vec![],
    };
    let transceiver = sender_pc.add_transceiver(MediaStreamTrack::Video(track), init).unwrap();
    let h264: Vec<_> = factory
        .get_rtp_sender_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| c.mime_type.eq_ignore_ascii_case("video/h264"))
        .collect();
    assert!(!h264.is_empty(), "H264 is not offered: the OS encoder was not registered");
    transceiver.set_codec_preferences(h264).unwrap();
    transceiver.sender().set_video_encoder_backend(backend);

    let offer = sender_pc.create_offer(OfferOptions::default()).await.unwrap();
    sender_pc.set_local_description(offer.clone()).await.unwrap();
    receiver_pc.set_remote_description(offer).await.unwrap();
    let answer = receiver_pc.create_answer(AnswerOptions::default()).await.unwrap();
    receiver_pc.set_local_description(answer.clone()).await.unwrap();
    sender_pc.set_remote_description(answer).await.unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), track_rx.recv())
        .await
        .expect("no track")
        .unwrap();
    let MediaStreamTrack::Video(remote) = event.track else { panic!("not a video track") };
    let mut stream = NativeVideoStream::new(remote);

    let (mut received, mut size, mut luma_error) = (0, (0, 0), f64::MAX);
    let mut frame = VideoFrame::new(VideoRotation::VideoRotation0, I420Buffer::new(width, height));
    let mut ticker = tokio::time::interval(Duration::from_millis(33));
    let mut tick = 0;
    while tick < 240 {
        tokio::select! {
            _ = ticker.tick() => {
                draw(&mut frame.buffer, width, height, tick);
                source.capture_frame(&frame);
                tick += 1;
            }
            Some(c) = for_receiver.recv() => receiver_pc.add_ice_candidate(c).await.unwrap(),
            Some(c) = for_sender.recv() => sender_pc.add_ice_candidate(c).await.unwrap(),
            Some(got) = stream.next() => {
                received += 1;
                let i420 = got.buffer.to_i420();
                size = (i420.width(), i420.height());
                if size == (width, height) {
                    luma_error = mean_luma_error(&i420, width, height);
                }
            }
        }
    }

    let mut out = Outcome {
        encoder: String::new(),
        encoder_power_efficient: false,
        decoder: String::new(),
        encoded: 0,
        decoded: 0,
        received,
        size,
        luma_error,
    };
    for stat in sender_pc.get_stats().await.unwrap() {
        if let RtcStats::OutboundRtp(s) = stat {
            out.encoder = s.outbound.encoder_implementation;
            out.encoder_power_efficient = s.outbound.power_efficient_encoder;
            out.encoded = s.outbound.frames_encoded;
            println!(
                "limited by {:?}, target {} bps, {:.1} ms per frame",
                s.outbound.quality_limitation_reason,
                s.outbound.target_bitrate,
                1000.0 * s.outbound.total_encode_time / s.outbound.frames_encoded.max(1) as f64
            );
        }
    }
    for stat in receiver_pc.get_stats().await.unwrap() {
        if let RtcStats::InboundRtp(s) = stat {
            out.decoder = s.inbound.decoder_implementation;
            out.decoded = s.inbound.frames_decoded;
        }
    }
    sender_pc.close();
    receiver_pc.close();
    println!(
        "backend={backend:?} {width}x{height} encoder={:?} (power efficient: {}) decoder={:?} \
         encoded={} decoded={} received={} luma error={:.2}",
        out.encoder,
        out.encoder_power_efficient,
        out.decoder,
        out.encoded,
        out.decoded,
        out.received,
        out.luma_error
    );
    out
}

fn mean_luma_error(frame: &I420Buffer, width: u32, height: u32) -> f64 {
    let stride = frame.strides().0 as usize;
    let y = frame.data().0;
    // Stay clear of the moving bar.
    let cols = (width * 3 / 4) as usize - 32;
    let mut total = 0u64;
    for row in 0..height as usize {
        for col in 0..cols {
            total += y[row * stride + col].abs_diff(fixed_luma(col, row, width, height)) as u64;
        }
    }
    total as f64 / (cols * height as usize) as f64
}

fn assert_from_os(out: &Outcome, width: u32, height: u32) {
    let os = if cfg!(windows) { "MediaFoundation" } else { "VideoToolbox" };
    assert!(out.encoder.contains(os), "encoder is {:?}", out.encoder);
    assert!(out.decoder.contains(os), "decoder is {:?}", out.decoder);
    assert_eq!(out.size, (width, height));
    assert!(out.received >= 60, "only {} frames arrived", out.received);
    assert!(out.luma_error < 4.0, "picture differs: {}", out.luma_error);
}

#[tokio::test(flavor = "multi_thread")]
async fn h264_auto_uses_the_os_codec() {
    let _ = env_logger::builder().is_test(true).try_init();
    let out = send_h264(VideoEncoderBackend::Auto, 1280, 720).await;
    assert_from_os(&out, 1280, 720);
}

#[tokio::test(flavor = "multi_thread")]
async fn h264_software_request_falls_back_to_the_os_codec() {
    let _ = env_logger::builder().is_test(true).try_init();
    let out = send_h264(VideoEncoderBackend::Software, 1280, 720).await;
    assert_from_os(&out, 1280, 720);
}

#[tokio::test(flavor = "multi_thread")]
async fn h264_1080p_uses_the_os_codec() {
    let _ = env_logger::builder().is_test(true).try_init();
    let out = send_h264(VideoEncoderBackend::Auto, 1920, 1080).await;
    assert_from_os(&out, 1920, 1080);
}

#[test]
fn built_in_software_backend_has_no_h264() {
    let codecs =
        PeerConnectionFactory::default().video_encoder_codecs(VideoEncoderBackend::Software);
    println!("software codecs: {codecs:?}");
    assert!(!format!("{codecs:?}").to_lowercase().contains("h264"));
}
