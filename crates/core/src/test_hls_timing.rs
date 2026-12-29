#![cfg(feature = "debug-hls")]
use crate::egress::{EncoderOrSourceStream, EncoderVariant, EncoderVariantGroup};
use crate::generator::FrameGenerator;
use crate::mux::{HlsMuxer, SegmentType};
use crate::variant::{AudioVariant, VariantStream, VideoVariant};
use anyhow::{Context, Result};
use ffmpeg_rs_raw::ffmpeg_sys_the_third::{
    AV_CODEC_FLAG_GLOBAL_HEADER, AV_NOPTS_VALUE, AV_PROFILE_H264_MAIN, AVMediaType, AVPictureType,
    AVPixelFormat, AVRational, AVSampleFormat, av_q2d,
};
use ffmpeg_rs_raw::{Demuxer, Encoder};
use m3u8_rs::{MediaSegmentType, parse_media_playlist};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct HlsTimingResult {
    pub playlist_duration: f32,
    pub actual_duration: f64,
    pub video_duration: f64,
    pub audio_duration: f64,
    pub difference: f64,
    pub segment_name: String,
    pub is_partial: bool,
    pub independent: bool,
}

#[derive(Debug)]
pub struct HlsTimingTestResult {
    pub total_segments: usize,
    pub full_segments: usize,
    pub partial_segments: usize,
    pub independent_partials: usize,
    pub total_playlist_duration: f32,
    pub total_actual_duration: f64,
    pub total_difference: f64,
    pub average_difference: f64,
    pub min_difference: f64,
    pub max_difference: f64,
    pub problematic_segments: Vec<HlsTimingResult>,
    pub segments: Vec<HlsTimingResult>,
    pub test_duration: Duration,
    pub success: bool,
    pub error_message: Option<String>,
}

impl HlsTimingTestResult {
    /// Check if the HLS timing test passed based on thresholds
    pub fn passes(&self, max_avg_diff: f64, max_individual_diff: f64) -> bool {
        self.success
            && self.average_difference.abs() <= max_avg_diff
            && self
                .problematic_segments
                .iter()
                .all(|s| s.difference.abs() <= max_individual_diff)
    }

    /// Get a summary of the test results
    pub fn summary(&self) -> String {
        if !self.success {
            return format!(
                "FAILED: {}",
                self.error_message.as_deref().unwrap_or("Unknown error")
            );
        }

        format!(
            "PASSED: {} segments, avg diff: {:.3}s, {} problematic",
            self.total_segments,
            self.average_difference,
            self.problematic_segments.len()
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct TestStreamSpec {
    width: u16,
    height: u16,
    video_bitrate: u64,
    audio_bitrate: u64,
    constrain_rate: bool,
    realtime: bool,
    rtmp_timing: bool,
}

impl Default for TestStreamSpec {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            video_bitrate: 1_000_000,
            audio_bitrate: 128_000,
            constrain_rate: false,
            realtime: false,
            rtmp_timing: false,
        }
    }
}

pub struct HlsTimingTester {
    max_avg_difference: f64,
    max_individual_difference: f64,
    problematic_threshold: f64,
}

impl Default for HlsTimingTester {
    fn default() -> Self {
        Self {
            max_avg_difference: 0.1,        // 100ms average difference
            max_individual_difference: 0.5, // 500ms individual difference
            problematic_threshold: 0.2,     // 200ms considered problematic
        }
    }
}

impl HlsTimingTester {
    pub fn new(max_avg_diff: f64, max_individual_diff: f64, problematic_threshold: f64) -> Self {
        Self {
            max_avg_difference: max_avg_diff,
            max_individual_difference: max_individual_diff,
            problematic_threshold,
        }
    }

    /// Generate and test HLS stream with test pattern
    pub fn test_generated_stream(
        &self,
        output_dir: &Path,
        duration_seconds: f32,
        segment_type: SegmentType,
    ) -> Result<HlsTimingTestResult> {
        let start_time = Instant::now();

        // Generate test stream
        let stream_id = Uuid::new_v4();
        let out_dir = output_dir.join(stream_id.to_string());
        let (_muxer, hls_dir) =
            self.generate_test_stream(&out_dir, duration_seconds, segment_type)?;

        // Test the generated stream
        match self.test_stream_timing_internal(&hls_dir) {
            Ok(mut result) => {
                result.test_duration = start_time.elapsed();
                result.success =
                    result.passes(self.max_avg_difference, self.max_individual_difference);
                Ok(result)
            }
            Err(e) => Ok(HlsTimingTestResult {
                total_segments: 0,
                full_segments: 0,
                partial_segments: 0,
                independent_partials: 0,
                total_playlist_duration: 0.0,
                total_actual_duration: 0.0,
                total_difference: 0.0,
                average_difference: 0.0,
                min_difference: 0.0,
                max_difference: 0.0,
                problematic_segments: Vec::new(),
                segments: Vec::new(),
                test_duration: start_time.elapsed(),
                success: false,
                error_message: Some(e.to_string()),
            }),
        }
    }

    /// Generate test HLS stream with test pattern
    fn generate_test_stream(
        &self,
        output_dir: &Path,
        duration_seconds: f32,
        segment_type: SegmentType,
    ) -> Result<(HlsMuxer, PathBuf)> {
        self.generate_test_stream_with(
            output_dir,
            duration_seconds,
            segment_type,
            TestStreamSpec::default(),
        )
    }

    fn generate_test_stream_with(
        &self,
        output_dir: &Path,
        duration_seconds: f32,
        segment_type: SegmentType,
        spec: TestStreamSpec,
    ) -> Result<(HlsMuxer, PathBuf)> {
        const VIDEO_FPS: f32 = 30.0;
        const SAMPLE_RATE: u32 = 44100;
        let video_width: u16 = spec.width;
        let video_height: u16 = spec.height;
        let video_bitrate: u64 = spec.video_bitrate;
        let audio_bitrate: u64 = spec.audio_bitrate;

        // Determine if GLOBAL_HEADER is needed for fMP4
        let need_global_header = segment_type == SegmentType::FMP4;

        // Create video encoder
        // NOTE: tune=zerolatency matches the production encoder config
        // (EgressEncoderConfig::default_video_h264). Without it x264's
        // lookahead delays video output ~2s behind audio and the interleave
        // queue flush at the first segment split dumps that much future audio
        // into segment 1, skewing the timing analysis.
        let keyframe_interval = (VIDEO_FPS * 2.0) as u16; // 2 second keyframe interval
        let video_level = VideoVariant {
            width: video_width,
            height: video_height,
            fps: VIDEO_FPS,
            bitrate: video_bitrate,
            ..Default::default()
        }
        .resolved_level();
        let production_video = VideoVariant {
            width: video_width,
            height: video_height,
            fps: 1000.0 / 33.0,
            bitrate: video_bitrate,
            codec: "h264".to_string(),
            preset: Some("veryfast".to_string()),
            tune: Some("zerolatency".to_string()),
            profile: AV_PROFILE_H264_MAIN as u32,
            level: video_level,
            gop: 60,
            pixel_format: "yuv420p".to_string(),
            max_b_frames: 3,
            ..Default::default()
        };
        let mut video_encoder = if spec.rtmp_timing {
            production_video.create_encoder(need_global_header)?
        } else {
            unsafe {
                let mut encoder = Encoder::new_with_name("libx264")?
                    .with_stream_index(0)
                    .with_framerate(VIDEO_FPS)?
                    .with_bitrate(video_bitrate as i64)
                    .with_pix_fmt(AVPixelFormat::YUV420P)
                    .with_width(video_width as _)
                    .with_height(video_height as _)
                    .with_level(video_level as _)
                    .with_profile(AV_PROFILE_H264_MAIN)
                    .with_options(|ctx| {
                        (*ctx).gop_size = keyframe_interval as _;
                        (*ctx).keyint_min = keyframe_interval as _;
                        (*ctx).max_b_frames = 3;

                        if need_global_header {
                            (*ctx).flags |= AV_CODEC_FLAG_GLOBAL_HEADER as i32;
                        }
                    });

                let mut opts = HashMap::new();
                opts.insert("preset".to_string(), "veryfast".to_string());
                opts.insert("tune".to_string(), "zerolatency".to_string());
                if spec.constrain_rate {
                    opts.insert(
                        "x264-params".to_string(),
                        format!(
                            "vbv-maxrate={}:vbv-bufsize={}",
                            video_bitrate / 1000,
                            video_bitrate / 1000
                        ),
                    );
                }
                encoder.open(Some(opts))?
            }
        };

        // Create audio encoder
        let mut audio_encoder = unsafe {
            let mut encoder = Encoder::new_with_name("aac")?
                .with_stream_index(1)
                .with_default_channel_layout(1)
                .with_bitrate(audio_bitrate as i64)
                .with_sample_format(AVSampleFormat::FLTP)
                .with_sample_rate(SAMPLE_RATE as _)?;

            if need_global_header {
                encoder = encoder.with_options(|ctx| {
                    (*ctx).flags |= AV_CODEC_FLAG_GLOBAL_HEADER as i32;
                });
            }

            encoder.open(None)?
        };

        // Create variant streams
        let video_stream = VideoVariant {
            id: Uuid::new_v4(),
            src_index: 0,
            width: video_width,
            height: video_height,
            fps: VIDEO_FPS,
            bitrate: video_bitrate,
            codec: "libx264".to_string(),
            preset: Some("fast".to_string()),
            profile: AV_PROFILE_H264_MAIN as u32,
            level: video_level,
            gop: (VIDEO_FPS * 2.0) as _,
            pixel_format: "yuv420p".to_string(),
            tune: None,
            max_b_frames: 0,
            color_space: "bt709".to_string(),
            color_range: "tv".to_string(),
            scale_mode: None,
        };

        let audio_stream = AudioVariant {
            id: Uuid::new_v4(),
            src_index: 1,
            bitrate: audio_bitrate,
            codec: "aac".to_string(),
            channels: 1,
            sample_rate: SAMPLE_RATE as _,
            sample_format: "fltp".to_string(),
        };

        let video_variant = VariantStream::Video(video_stream.clone());
        let audio_variant = VariantStream::Audio(audio_stream.clone());
        let groups = vec![EncoderVariantGroup {
            id: Uuid::new_v4(),
            streams: vec![
                EncoderVariant {
                    variant: &video_variant,
                    stream: EncoderOrSourceStream::Encoder(&video_encoder),
                },
                EncoderVariant {
                    variant: &audio_variant,
                    stream: EncoderOrSourceStream::Encoder(&audio_encoder),
                },
            ],
        }];

        // Create HLS muxer
        let mut hls_muxer = HlsMuxer::new(output_dir.to_path_buf(), &groups, segment_type, 2.0)?;
        hls_muxer.open()?;

        // Create frame generator
        let frame_size = unsafe { (*audio_encoder.codec_context()).frame_size as _ };
        let mut frame_gen = FrameGenerator::new(
            VIDEO_FPS,
            video_width,
            video_height,
            AVPixelFormat::YUV420P,
            SAMPLE_RATE,
            frame_size,
            1,
            AVRational {
                num: 1,
                den: VIDEO_FPS as i32,
            },
            AVRational {
                num: 1,
                den: SAMPLE_RATE as i32,
            },
        )?;
        frame_gen.set_realtime(false);

        // Generate frames for the specified duration
        let total_video_frames = (duration_seconds * VIDEO_FPS) as u64;
        let mut video_frames_generated = 0;

        while video_frames_generated < total_video_frames {
            unsafe {
                frame_gen.begin()?;
                frame_gen.write_text(
                    &format!("Video Frame: {}", video_frames_generated),
                    40.0,
                    50.0,
                    50.0,
                )?;
                frame_gen.write_text(
                    &format!("Time: {:.1}s", video_frames_generated as f32 / VIDEO_FPS),
                    40.0,
                    50.0,
                    100.0,
                )?;

                let frame = frame_gen.next()?;
                let Some(mut frame) = frame else {
                    tracing::warn!("FrameGenerator returned null frame unexpectedly");
                    break;
                };
                if spec.rtmp_timing && frame.sample_rate == 0 {
                    let ms = (video_frames_generated as f64 * 1000.0 / 30.0).round() as i64;
                    frame.pts = ms * 90;
                    frame.duration = 33 * 90;
                    frame.pict_type = if video_frames_generated % 60 == 0 {
                        AVPictureType::I
                    } else {
                        AVPictureType::NONE
                    };
                }

                // Determine if this is audio or video frame and encode accordingly
                if frame.sample_rate > 0 {
                    // Audio frame - don't increment video counter
                    tracing::debug!("Generated audio frame, PTS: {}", frame.pts);
                    for pkt in audio_encoder.encode_frame(Some(&frame))? {
                        let result = hls_muxer.mux_packet(pkt, &audio_stream.id)?;
                        if let crate::egress::EgressResult::Segments {
                            created,
                            deleted: _,
                        } = result
                        {
                            for segment in created {
                                tracing::debug!("Created audio segment: {:?}", segment.path);
                            }
                        }
                    }
                } else {
                    // Video frame - increment video counter
                    tracing::debug!(
                        "Generated video frame {}, PTS: {}",
                        video_frames_generated,
                        (*frame).pts
                    );
                    for pkt in video_encoder.encode_frame(Some(&frame))? {
                        let result = hls_muxer.mux_packet(pkt, &video_stream.id)?;
                        if let crate::egress::EgressResult::Segments {
                            created,
                            deleted: _,
                        } = result
                        {
                            for segment in created {
                                tracing::debug!("Created video segment: {:?}", segment.path);
                            }
                        }
                    }
                    video_frames_generated += 1;
                    if spec.realtime {
                        std::thread::sleep(Duration::from_secs_f32(1.0 / VIDEO_FPS));
                    }
                }
            }
        }

        // Flush encoders to ensure all packets are written
        unsafe {
            // Flush video encoder
            for pkt in video_encoder.encode_frame(None)? {
                hls_muxer.mux_packet(pkt, &video_stream.id)?;
            }

            // Flush audio encoder
            for pkt in audio_encoder.encode_frame(None)? {
                hls_muxer.mux_packet(pkt, &audio_stream.id)?;
            }
        }

        tracing::info!(
            "Generated {} video frames ({:.1}s) of test HLS stream at {:?}",
            video_frames_generated,
            video_frames_generated as f32 / VIDEO_FPS,
            output_dir
        );

        // Debug: List what files were actually created
        if let Ok(entries) = std::fs::read_dir(&output_dir) {
            for entry in entries.flatten() {
                tracing::info!("Created file: {:?}", entry.path());
                if entry.path().is_dir() {
                    if let Ok(subentries) = std::fs::read_dir(entry.path()) {
                        for subentry in subentries.flatten() {
                            tracing::info!("  - {:?}", subentry.path());
                        }
                    }
                }
            }
        }

        Ok((hls_muxer, output_dir.to_path_buf()))
    }

    /// Test HLS timing for a specific stream directory
    pub fn test_stream_timing(&self, hls_dir: &Path) -> HlsTimingTestResult {
        let start_time = Instant::now();

        match self.test_stream_timing_internal(hls_dir) {
            Ok(mut result) => {
                result.test_duration = start_time.elapsed();
                result.success =
                    result.passes(self.max_avg_difference, self.max_individual_difference);
                result
            }
            Err(e) => HlsTimingTestResult {
                total_segments: 0,
                full_segments: 0,
                partial_segments: 0,
                independent_partials: 0,
                total_playlist_duration: 0.0,
                total_actual_duration: 0.0,
                total_difference: 0.0,
                average_difference: 0.0,
                min_difference: 0.0,
                max_difference: 0.0,
                problematic_segments: Vec::new(),
                segments: Vec::new(),
                test_duration: start_time.elapsed(),
                success: false,
                error_message: Some(e.to_string()),
            },
        }
    }

    fn test_stream_timing_internal(&self, hls_dir: &Path) -> Result<HlsTimingTestResult> {
        let top_path = hls_dir.join("live.m3u8");

        if !top_path.exists() {
            return Err(anyhow::anyhow!(
                "Playlist file does not exist: {:?}",
                top_path
            ));
        }

        // The top-level live.m3u8 is a master playlist. Resolve it down to the
        // first video variant's media playlist (which is what carries segments).
        let top_raw = fs::read(&top_path).context("Failed to read playlist file")?;
        let (hls_dir, playlist_path) = match m3u8_rs::parse_playlist_res(&top_raw) {
            Ok(m3u8_rs::Playlist::MasterPlaylist(master)) => {
                let variant = master
                    .variants
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("master playlist has no variants"))?;
                let media_path = hls_dir.join(&variant.uri);
                let base = media_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| hls_dir.to_path_buf());
                (base, media_path)
            }
            _ => (hls_dir.to_path_buf(), top_path.clone()),
        };
        let hls_dir = hls_dir.as_path();

        // Parse the (variant) media playlist
        let playlist_content =
            fs::read_to_string(&playlist_path).context("Failed to read playlist file")?;

        let (_, playlist) = parse_media_playlist(playlist_content.as_bytes())
            .map_err(|e| anyhow::anyhow!("Failed to parse playlist: {:?}", e))?;

        // fMP4 segments are headerless moof/mdat fragments; the EXT-X-MAP init
        // segment must be prepended for the demuxer to parse them
        let init_data: Option<Vec<u8>> = playlist_content
            .lines()
            .find(|l| l.starts_with("#EXT-X-MAP"))
            .and_then(|l| l.split("URI=\"").nth(1))
            .and_then(|l| l.split('"').next())
            .and_then(|uri| fs::read(hls_dir.join(uri)).ok());

        let mut segments = Vec::new();
        let mut total_playlist_duration = 0.0f32;
        let mut total_actual_duration = 0.0f64;

        // Analyze each segment
        for segment_type in &playlist.segments {
            match segment_type {
                MediaSegmentType::Full(segment) => {
                    let segment_path = hls_dir.join(&segment.uri);

                    if !segment_path.exists() {
                        continue; // Skip missing segments
                    }

                    let durations = self.analyze_segment(&segment_path, init_data.as_deref())?;
                    let actual_duration = durations.total_duration;
                    let video_duration = durations.video_duration;
                    let audio_duration = durations.audio_duration;
                    let playlist_duration = segment.duration;
                    let difference = actual_duration - playlist_duration as f64;

                    let result = HlsTimingResult {
                        playlist_duration,
                        actual_duration,
                        video_duration,
                        audio_duration,
                        difference,
                        segment_name: segment.uri.clone(),
                        is_partial: false,
                        independent: false,
                    };

                    segments.push(result);
                    total_playlist_duration += playlist_duration;
                    total_actual_duration += actual_duration;
                }
                MediaSegmentType::Partial(partial) => {
                    let segment_path = hls_dir.join(&partial.uri);

                    if !segment_path.exists() {
                        continue; // Skip missing segments
                    }

                    let durations = if let Some(byte_range) = &partial.byte_range {
                        self.analyze_partial_segment(
                            &segment_path,
                            byte_range.length,
                            byte_range.offset,
                            init_data.as_deref(),
                        )?
                    } else {
                        self.analyze_segment(&segment_path, init_data.as_deref())?
                    };

                    let actual_duration = durations.total_duration;
                    let video_duration = durations.video_duration;
                    let audio_duration = durations.audio_duration;
                    let playlist_duration = partial.duration as f32;
                    let difference = actual_duration - playlist_duration as f64;

                    let result = HlsTimingResult {
                        playlist_duration,
                        actual_duration,
                        video_duration,
                        audio_duration,
                        difference,
                        segment_name: partial.uri.clone(),
                        is_partial: true,
                        independent: partial.independent,
                    };

                    segments.push(result);
                    total_playlist_duration += playlist_duration;
                    total_actual_duration += actual_duration;
                }
                MediaSegmentType::PreloadHint(_) => {
                    // Skip preload hints
                    continue;
                }
            }
        }

        // Calculate statistics
        let full_segments = segments.iter().filter(|s| !s.is_partial).count();
        let partial_segments = segments.iter().filter(|s| s.is_partial).count();
        let independent_partials = segments
            .iter()
            .filter(|s| s.is_partial && s.independent)
            .count();
        let total_difference = total_actual_duration - total_playlist_duration as f64;
        let average_difference = if !segments.is_empty() {
            total_difference / segments.len() as f64
        } else {
            0.0
        };

        let differences: Vec<f64> = segments.iter().map(|s| s.difference).collect();
        let min_difference = differences.iter().fold(f64::INFINITY, |a, &b| a.min(b));
        let max_difference = differences.iter().fold(f64::NEG_INFINITY, |a, &b| a.max(b));

        // Find problematic segments
        let problematic_segments: Vec<HlsTimingResult> = segments
            .iter()
            .filter(|s| s.difference.abs() > self.problematic_threshold)
            .cloned()
            .collect();

        Ok(HlsTimingTestResult {
            total_segments: segments.len(),
            full_segments,
            partial_segments,
            independent_partials,
            total_playlist_duration,
            total_actual_duration,
            total_difference,
            average_difference,
            min_difference,
            max_difference,
            problematic_segments,
            segments,
            test_duration: Duration::from_secs(0), // Will be set by caller
            success: true,                         // Will be determined by caller
            error_message: None,
        })
    }

    /// Test multiple HLS streams concurrently
    pub async fn test_multiple_streams(
        &self,
        hls_dirs: Vec<PathBuf>,
    ) -> HashMap<PathBuf, HlsTimingTestResult> {
        let mut results = HashMap::new();

        // Run tests concurrently
        let futures: Vec<_> = hls_dirs
            .into_iter()
            .map(|dir| {
                let tester = HlsTimingTester::new(
                    self.max_avg_difference,
                    self.max_individual_difference,
                    self.problematic_threshold,
                );
                let dir_clone = dir.clone();
                async move {
                    let result =
                        tokio::task::spawn_blocking(move || tester.test_stream_timing(&dir_clone))
                            .await
                            .unwrap_or_else(|_| HlsTimingTestResult {
                                total_segments: 0,
                                full_segments: 0,
                                partial_segments: 0,
                                independent_partials: 0,
                                total_playlist_duration: 0.0,
                                total_actual_duration: 0.0,
                                total_difference: 0.0,
                                average_difference: 0.0,
                                min_difference: 0.0,
                                max_difference: 0.0,
                                problematic_segments: Vec::new(),
                                segments: Vec::new(),
                                test_duration: Duration::from_secs(0),
                                success: false,
                                error_message: Some("Task panicked".to_string()),
                            });
                    (dir, result)
                }
            })
            .collect();

        for fut in futures {
            let (dir, result) = fut.await;
            results.insert(dir, result);
        }

        results
    }

    fn analyze_segment(&self, path: &Path, init: Option<&[u8]>) -> Result<SegmentDurations> {
        let file = fs::File::open(path)
            .with_context(|| format!("Failed to open file: {}", path.display()))?;
        self.analyze_segment_with_reader(Self::with_init_prefix(init, file))
    }

    fn analyze_partial_segment(
        &self,
        path: &Path,
        length: u64,
        offset: Option<u64>,
        init: Option<&[u8]>,
    ) -> Result<SegmentDurations> {
        let reader = ByteRangeReader::new(path, length, offset)?;
        self.analyze_segment_with_reader(Self::with_init_prefix(init, reader))
    }

    /// Chain the fMP4 init segment (when present) in front of a segment reader
    fn with_init_prefix<R: Read + 'static>(init: Option<&[u8]>, reader: R) -> Box<dyn Read> {
        match init {
            Some(data) => Box::new(std::io::Cursor::new(data.to_vec()).chain(reader)),
            None => Box::new(reader),
        }
    }

    fn analyze_segment_with_reader(&self, reader: Box<dyn Read>) -> Result<SegmentDurations> {
        let mut demuxer = Demuxer::new_custom_io(reader, None)?;

        unsafe {
            demuxer.probe_input()?;
        }

        let mut video_start_pts = AV_NOPTS_VALUE;
        let mut video_end_pts = AV_NOPTS_VALUE;
        let mut audio_start_pts = AV_NOPTS_VALUE;
        let mut audio_end_pts = AV_NOPTS_VALUE;
        let mut video_last_duration = 0i64;
        let mut audio_last_duration = 0i64;
        let mut video_stream_idx: Option<usize> = None;
        let mut audio_stream_idx: Option<usize> = None;

        // Read all packets and track timing
        loop {
            let packet_result = unsafe { demuxer.get_packet() };
            match packet_result {
                Ok((pkt, stream)) => {
                    let Some(pkt) = pkt else {
                        break;
                    };

                    unsafe {
                        let codec_type = (*(*stream).codecpar).codec_type;
                        let pts = pkt.pts;
                        let duration = pkt.duration;
                        let current_stream_idx = (*stream).index as usize;

                        match codec_type {
                            AVMediaType::VIDEO => {
                                if video_stream_idx.is_none() {
                                    video_stream_idx = Some(current_stream_idx);
                                }
                                if pts != AV_NOPTS_VALUE {
                                    if video_start_pts == AV_NOPTS_VALUE {
                                        video_start_pts = pts;
                                    }
                                    video_end_pts = pts;
                                    video_last_duration = duration;
                                }
                            }
                            AVMediaType::AUDIO => {
                                if audio_stream_idx.is_none() {
                                    audio_stream_idx = Some(current_stream_idx);
                                }
                                if pts != AV_NOPTS_VALUE {
                                    if audio_start_pts == AV_NOPTS_VALUE {
                                        audio_start_pts = pts;
                                    }
                                    audio_end_pts = pts;
                                    audio_last_duration = duration;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => break,
            }
        }

        // Calculate durations
        let video_duration = if let Some(stream_idx) = video_stream_idx {
            if video_start_pts != AV_NOPTS_VALUE && video_end_pts != AV_NOPTS_VALUE {
                unsafe {
                    let stream = demuxer.get_stream(stream_idx)?;
                    let time_base = (*stream).time_base;
                    let pts_duration = (video_end_pts - video_start_pts) as f64 * av_q2d(time_base);
                    let last_pkt_duration = video_last_duration as f64 * av_q2d(time_base);
                    pts_duration + last_pkt_duration
                }
            } else {
                0.0
            }
        } else {
            0.0
        };

        let audio_duration = if let Some(stream_idx) = audio_stream_idx {
            if audio_start_pts != AV_NOPTS_VALUE && audio_end_pts != AV_NOPTS_VALUE {
                unsafe {
                    let stream = demuxer.get_stream(stream_idx)?;
                    let time_base = (*stream).time_base;
                    let pts_duration = (audio_end_pts - audio_start_pts) as f64 * av_q2d(time_base);
                    let last_pkt_duration = audio_last_duration as f64 * av_q2d(time_base);
                    pts_duration + last_pkt_duration
                }
            } else {
                0.0
            }
        } else {
            0.0
        };

        let total_duration = video_duration.max(audio_duration);

        Ok(SegmentDurations {
            total_duration,
            video_duration,
            audio_duration,
        })
    }
}

#[derive(Debug)]
struct SegmentDurations {
    total_duration: f64,
    video_duration: f64,
    audio_duration: f64,
}

/// Custom IO reader for byte range access
struct ByteRangeReader {
    file: fs::File,
    start_offset: u64,
    length: u64,
    current_pos: u64,
}

impl ByteRangeReader {
    fn new(path: &Path, length: u64, offset: Option<u64>) -> Result<Self> {
        use std::io::{Seek, SeekFrom};

        let mut file = fs::File::open(path)
            .with_context(|| format!("Failed to open file: {}", path.display()))?;

        let start_offset = offset.unwrap_or(0);
        file.seek(SeekFrom::Start(start_offset))
            .with_context(|| format!("Failed to seek to offset {}", start_offset))?;

        Ok(ByteRangeReader {
            file,
            start_offset,
            length,
            current_pos: 0,
        })
    }
}

impl Read for ByteRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.length - self.current_pos;
        if remaining == 0 {
            return Ok(0);
        }

        let to_read = std::cmp::min(buf.len() as u64, remaining) as usize;
        let bytes_read = self.file.read(&mut buf[..to_read])?;
        self.current_pos += bytes_read as u64;
        Ok(bytes_read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_timing_tester_creation() {
        let tester = HlsTimingTester::default();
        assert_eq!(tester.max_avg_difference, 0.1);
        assert_eq!(tester.max_individual_difference, 0.5);
        assert_eq!(tester.problematic_threshold, 0.2);
    }

    #[test]
    fn test_timing_result_passes() {
        let result = HlsTimingTestResult {
            total_segments: 10,
            full_segments: 8,
            partial_segments: 2,
            independent_partials: 1,
            total_playlist_duration: 20.0,
            total_actual_duration: 20.05,
            total_difference: 0.05,
            average_difference: 0.005,
            min_difference: -0.01,
            max_difference: 0.02,
            problematic_segments: Vec::new(),
            segments: Vec::new(),
            test_duration: Duration::from_millis(100),
            success: true,
            error_message: None,
        };

        assert!(result.passes(0.1, 0.5));
        assert!(!result.passes(0.001, 0.5));
    }

    #[test]
    fn test_missing_playlist() {
        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::default();
        let result = tester.test_stream_timing(temp_dir.path());

        assert!(!result.success);
        assert!(result.error_message.is_some());
        assert!(result.error_message.unwrap().contains("does not exist"));
    }

    #[ignore]
    #[test]
    fn test_generated_hls_stream_mpegts() {
        tracing_subscriber::fmt::try_init().ok();

        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::new(0.2, 1.0, 0.5); // More lenient thresholds for test

        let result = tester.test_generated_stream(
            temp_dir.path(),
            10.0, // 10 seconds
            SegmentType::MPEGTS,
        );

        match result {
            Ok(test_result) => {
                assert!(
                    test_result.success,
                    "Test should pass: {}",
                    test_result.summary()
                );
                assert!(
                    test_result.total_segments > 0,
                    "Should have generated segments"
                );
                // 10s of input yields 4 COMPLETED 2s segments in the playlist
                // (the in-progress 8-10s segment is only published once the
                // next keyframe closes it, and MPEG-TS has no partials)
                assert!(
                    test_result.total_playlist_duration >= 7.5,
                    "Should have ~8s of completed content, got {}",
                    test_result.total_playlist_duration
                );
                assert!(test_result.full_segments > 0, "Should have full segments");
                println!("✓ MPEG-TS test passed: {}", test_result.summary());
            }
            Err(e) => {
                panic!("Test generation failed: {}", e);
            }
        }
    }

    #[test]
    fn rtmp_timed_frames_stay_evenly_spaced_across_parts() {
        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::new(0.2, 1.0, 0.5);
        let production_b_frames = 3;
        for (segment_type, ext) in [(SegmentType::FMP4, "m4s"), (SegmentType::MPEGTS, "ts")] {
            let out = temp_dir.path().join(ext);
            let spec = TestStreamSpec {
                rtmp_timing: true,
                width: 320,
                height: 240,
                ..Default::default()
            };
            tester
                .generate_test_stream_with(&out, 8.0, segment_type, spec)
                .expect("generation failed");

            let mut pts = video_pts(&out, ext);
            pts.sort_unstable();
            assert!(pts.len() > 150, "{ext}: only {} video frames", pts.len());
            pts.truncate(pts.len() - (production_b_frames + 1));
            let rtmp_tick = 90;
            let evenly_spaced = 33 * 90 - rtmp_tick..=34 * 90 + rtmp_tick;
            let uneven: Vec<_> = pts
                .windows(2)
                .filter(|w| !evenly_spaced.contains(&(w[1] - w[0])))
                .map(|w| (w[0], w[1] - w[0]))
                .collect();
            assert!(uneven.is_empty(), "{ext}: (pts, delta) {uneven:?}");
        }
    }

    fn video_pts(dir: &Path, ext: &str) -> Vec<i64> {
        let mut pts = Vec::new();
        for variant in fs::read_dir(dir).unwrap().flatten() {
            let variant = variant.path();
            if !variant.is_dir() {
                continue;
            }
            let mut data = fs::read(variant.join("init.mp4")).unwrap_or_default();
            for idx in 1.. {
                let Ok(segment) = fs::read(variant.join(format!("{idx}.{ext}"))) else {
                    break;
                };
                data.extend(segment);
            }
            let mut demuxer = Demuxer::new_custom_io(std::io::Cursor::new(data), None).unwrap();
            unsafe {
                demuxer.probe_input().unwrap();
                while let Ok((Some(pkt), stream)) = demuxer.get_packet() {
                    if (*(*stream).codecpar).codec_type == AVMediaType::VIDEO {
                        pts.push(pkt.pts);
                    }
                }
            }
        }
        pts
    }

    /// Verify that fMP4 output produces a proper CMAF layout:
    /// - a master playlist with an EXT-X-MEDIA audio rendition group
    /// - a video variant that references the audio group (and carries no audio itself)
    /// - a separate shared audio rendition playlist + init segment
    #[ignore]
    #[test]
    fn test_cmaf_audio_grouping() {
        tracing_subscriber::fmt::try_init().ok();

        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::new(0.2, 1.0, 0.5);

        let (_muxer, out_dir) = tester
            .generate_test_stream(temp_dir.path(), 8.0, SegmentType::FMP4)
            .expect("generation failed");

        // Top-level live.m3u8 must be a master playlist
        let master_raw = fs::read(out_dir.join("live.m3u8")).unwrap();
        let master = match m3u8_rs::parse_playlist_res(&master_raw) {
            Ok(m3u8_rs::Playlist::MasterPlaylist(m)) => m,
            other => panic!("expected master playlist, got {:?}", other),
        };

        // There must be exactly one audio rendition group
        let audio_alts: Vec<_> = master
            .alternatives
            .iter()
            .filter(|a| a.media_type == m3u8_rs::AlternativeMediaType::Audio)
            .collect();
        assert_eq!(audio_alts.len(), 1, "expected one audio rendition group");
        let audio_alt = audio_alts[0];
        let audio_uri = audio_alt.uri.clone().expect("audio rendition needs URI");

        // Exactly one video variant, referencing the audio group, codecs listing audio
        assert_eq!(master.variants.len(), 1, "expected one video variant");
        let video = &master.variants[0];
        assert_eq!(
            video.audio.as_deref(),
            Some(audio_alt.group_id.as_str()),
            "video variant must reference the audio group"
        );
        let codecs = video.codecs.clone().unwrap_or_default();
        assert!(
            codecs.contains("avc1") && codecs.contains("mp4a"),
            "video CODECS must advertise both video and audio: {}",
            codecs
        );

        // The audio rendition playlist + init segment exist and are separate from video
        let audio_pl_path = out_dir.join(&audio_uri);
        assert!(
            audio_pl_path.exists(),
            "audio playlist missing: {:?}",
            audio_pl_path
        );
        let audio_dir = audio_pl_path.parent().unwrap();
        assert!(
            audio_dir.join("init.mp4").exists(),
            "audio init segment missing"
        );
        assert_ne!(
            audio_dir,
            out_dir.join(&video.uri).parent().unwrap(),
            "audio and video renditions must live in separate directories"
        );

        // Audio playlist must contain fMP4 segments and an EXT-X-MAP
        let audio_pl_raw = fs::read(&audio_pl_path).unwrap();
        let audio_pl = match m3u8_rs::parse_playlist_res(&audio_pl_raw) {
            Ok(m3u8_rs::Playlist::MediaPlaylist(m)) => m,
            other => panic!("expected audio media playlist, got {:?}", other),
        };
        let audio_segs = audio_pl
            .segments
            .iter()
            .filter(|s| matches!(s, MediaSegmentType::Full(_)))
            .count();
        assert!(audio_segs > 0, "audio rendition should have segments");

        println!(
            "✓ CMAF audio grouping: group={}, audio_uri={}, video_codecs={}, audio_segs={}",
            audio_alt.group_id, audio_uri, codecs, audio_segs
        );
    }

    fn with_headroom(bitrate: u64) -> u64 {
        bitrate + bitrate / 5
    }

    fn peak_segment_bitrate(dir: &Path, playlist: &str) -> f64 {
        let raw = fs::read(dir.join(playlist)).unwrap();
        let pl = match m3u8_rs::parse_playlist_res(&raw) {
            Ok(m3u8_rs::Playlist::MediaPlaylist(m)) => m,
            other => panic!("expected media playlist, got {:?}", other),
        };
        let dir = dir.join(playlist).parent().unwrap().to_path_buf();
        pl.segments
            .iter()
            .filter_map(|s| match s {
                MediaSegmentType::Full(seg) if seg.duration > 0.0 => {
                    let len = fs::metadata(dir.join(&seg.uri)).ok()?.len();
                    Some(len as f64 * 8.0 / seg.duration as f64)
                }
                _ => None,
            })
            .fold(0.0, f64::max)
    }

    #[test]
    fn bandwidth_covers_video_and_audio_and_peak_segment_bitrate_1080p() {
        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::new(0.2, 1.0, 0.5);
        let spec = TestStreamSpec {
            width: 1920,
            height: 1080,
            video_bitrate: 8_000_000,
            audio_bitrate: 128_000,
            constrain_rate: true,
            realtime: false,
            rtmp_timing: false,
        };
        let (_muxer, out_dir) = tester
            .generate_test_stream_with(temp_dir.path(), 20.0, SegmentType::FMP4, spec)
            .expect("generation failed");

        let master_raw = fs::read(out_dir.join("live.m3u8")).unwrap();
        let master = match m3u8_rs::parse_playlist_res(&master_raw) {
            Ok(m3u8_rs::Playlist::MasterPlaylist(m)) => m,
            other => panic!("expected master playlist, got {:?}", other),
        };
        let video = &master.variants[0];
        let audio_uri = master
            .alternatives
            .iter()
            .find(|a| a.media_type == m3u8_rs::AlternativeMediaType::Audio)
            .and_then(|a| a.uri.clone())
            .expect("audio rendition");

        let nominal = spec.video_bitrate + spec.audio_bitrate;
        assert_eq!(video.average_bandwidth, Some(nominal));
        assert_eq!(video.bandwidth, with_headroom(nominal));
        assert!(
            video.bandwidth > with_headroom(spec.video_bitrate),
            "BANDWIDTH must include the audio rendition"
        );

        let video_peak = peak_segment_bitrate(&out_dir, &video.uri);
        let audio_peak = peak_segment_bitrate(&out_dir, &audio_uri);
        let peak = video_peak + audio_peak;
        println!(
            "BANDWIDTH={} video_peak={:.0} audio_peak={:.0}",
            video.bandwidth, video_peak, audio_peak
        );
        assert!(video_peak > 0.0 && audio_peak > 0.0);
        assert!(
            video.bandwidth as f64 >= peak,
            "BANDWIDTH {} below measured peak {:.0}",
            video.bandwidth,
            peak
        );
    }

    /// Generate a stream into a fixed directory for external validation with
    /// Apple's `mediastreamvalidator`:
    /// ```sh
    /// HLS_OUT_DIR=/tmp/hls-validate cargo test -p zap-stream-core \
    ///   --features debug-hls generate_stream_for_validator -- --ignored
    /// (cd /tmp/hls-validate/<id> && python3 -m http.server 8090)
    /// mediastreamvalidator http://localhost:8090/live.m3u8
    /// ```
    #[ignore]
    #[test]
    fn generate_stream_for_validator() {
        tracing_subscriber::fmt::try_init().ok();
        let out = std::env::var("HLS_OUT_DIR").unwrap_or("/tmp/hls-validate".to_string());
        let out = PathBuf::from(out);
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();

        let tester = HlsTimingTester::new(0.2, 1.0, 0.5);
        let spec = if std::env::var("HLS_1080P").is_ok() {
            TestStreamSpec {
                width: 1920,
                height: 1080,
                video_bitrate: 8_000_000,
                audio_bitrate: 128_000,
                constrain_rate: true,
                realtime: true,
                rtmp_timing: false,
            }
        } else {
            TestStreamSpec::default()
        };
        let (_muxer, out_dir) = tester
            .generate_test_stream_with(
                &out,
                std::env::var("HLS_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(30.0),
                SegmentType::FMP4,
                spec,
            )
            .expect("generation failed");
        println!("Generated stream at: {}", out_dir.display());
    }

    /// LL-HLS invariants over a real generated fMP4 stream. Regression coverage for:
    /// - audio-only (CMAF rendition) playlists advertising PART-INF but never
    ///   publishing any EXT-X-PART (LL players stall on blocking reload)
    /// - part durations exceeding the advertised PART-TARGET
    /// - non-contiguous part byte-range chains
    /// - EXT-X-PRELOAD-HINT being emitted (the file-based segment handler cannot
    ///   serve open-ended ranges of a still-growing file without truncation)
    #[ignore]
    #[test]
    fn test_ll_hls_invariants() {
        tracing_subscriber::fmt::try_init().ok();

        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::new(0.2, 1.0, 0.5);

        let (_muxer, out_dir) = tester
            .generate_test_stream(temp_dir.path(), 8.0, SegmentType::FMP4)
            .expect("generation failed");

        // find every variant/rendition media playlist under the output dir
        let mut playlists = Vec::new();
        for entry in fs::read_dir(&out_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && path.join("live.m3u8").exists() {
                playlists.push(path.join("live.m3u8"));
            }
        }
        assert!(
            playlists.len() >= 2,
            "expected video variant + audio rendition playlists, found {}",
            playlists.len()
        );

        for pl_path in &playlists {
            let raw = fs::read(pl_path).unwrap();
            let pl = match m3u8_rs::parse_playlist_res(&raw) {
                Ok(m3u8_rs::Playlist::MediaPlaylist(m)) => m,
                other => panic!("expected media playlist at {:?}, got {:?}", pl_path, other),
            };

            let part_target = pl
                .part_inf
                .as_ref()
                .map(|p| p.part_target)
                .unwrap_or_default();
            assert!(
                part_target > 0.0,
                "{:?}: LL playlist must advertise PART-INF",
                pl_path
            );

            let mut part_count = 0usize;
            // (per current-file byte offset) -> verify contiguous byte-range chain
            let mut expected_offset: Option<u64> = None;
            for seg in &pl.segments {
                match seg {
                    MediaSegmentType::Partial(p) => {
                        part_count += 1;
                        // parts must not exceed PART-TARGET (small float tolerance)
                        assert!(
                            p.duration <= part_target + 0.001,
                            "{:?}: part duration {} exceeds PART-TARGET {}",
                            pl_path,
                            p.duration,
                            part_target
                        );
                        let br = p.byte_range.as_ref().expect("parts must be byte-ranged");
                        let offset = br.offset.unwrap_or(0);
                        if let Some(expected) = expected_offset
                            && offset != 0
                        {
                            assert_eq!(
                                offset, expected,
                                "{:?}: part byte-range chain not contiguous",
                                pl_path
                            );
                        }
                        expected_offset = Some(offset + br.length);
                    }
                    MediaSegmentType::Full(_) => {
                        // new segment file -> byte offsets restart
                        expected_offset = None;
                    }
                    MediaSegmentType::PreloadHint(h) => {
                        panic!("{:?}: preload hint must not be emitted: {:?}", pl_path, h);
                    }
                }
            }

            // Regression: every LL playlist (including the audio-only CMAF
            // rendition) must actually publish parts, otherwise LL players
            // block forever on _HLS_part reloads.
            assert!(
                part_count > 0,
                "{:?}: playlist advertises PART-INF but has no EXT-X-PART entries",
                pl_path
            );

            println!(
                "✓ LL invariants: {:?} parts={}, part_target={}",
                pl_path, part_count, part_target
            );
        }
    }

    #[ignore]
    #[test]
    fn test_generated_hls_stream_fmp4() {
        tracing_subscriber::fmt::try_init().ok();

        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::new(0.2, 1.0, 0.5); // More lenient thresholds for test

        let result = tester.test_generated_stream(
            temp_dir.path(),
            8.0, // 8 seconds
            SegmentType::FMP4,
        );

        match result {
            Ok(test_result) => {
                assert!(
                    test_result.success,
                    "Test should pass: {}",
                    test_result.summary()
                );
                assert!(
                    test_result.total_segments > 0,
                    "Should have generated segments"
                );
                assert!(
                    test_result.total_playlist_duration > 6.0,
                    "Should have ~8s of content"
                );
                assert!(test_result.full_segments > 0, "Should have full segments");
                println!("✓ fMP4 test passed: {}", test_result.summary());
            }
            Err(e) => {
                panic!("Test generation failed: {}", e);
            }
        }
    }

    #[ignore]
    #[test]
    fn test_30_second_stream() {
        tracing_subscriber::fmt::try_init().ok();

        let temp_dir = tempdir().unwrap();
        let tester = HlsTimingTester::default();

        let result = tester.test_generated_stream(
            temp_dir.path(),
            30.0, // 30 seconds as requested
            SegmentType::MPEGTS,
        );

        match result {
            Ok(test_result) => {
                println!("{:?}", test_result);
                println!("30-second stream test results:");
                println!("  Total segments: {}", test_result.total_segments);
                println!("  Full segments: {}", test_result.full_segments);
                println!("  Partial segments: {}", test_result.partial_segments);
                println!(
                    "  Total playlist duration: {:.1}s",
                    test_result.total_playlist_duration
                );
                println!(
                    "  Total actual duration: {:.1}s",
                    test_result.total_actual_duration
                );
                println!(
                    "  Average difference: {:.3}s",
                    test_result.average_difference
                );
                println!("  Test duration: {:?}", test_result.test_duration);
                println!("  Result: {}", test_result.summary());

                assert!(
                    test_result.success,
                    "30s test should pass: {}",
                    test_result.summary()
                );
                assert!(
                    test_result.total_segments >= 2,
                    "Should have multiple segments for 30s"
                );
                assert!(
                    test_result.total_playlist_duration >= 25.0,
                    "Should have ~30s of content"
                );

                if !test_result.problematic_segments.is_empty() {
                    println!("  Problematic segments:");
                    for seg in &test_result.problematic_segments {
                        println!(
                            "    {}: {:.3}s difference",
                            seg.segment_name, seg.difference
                        );
                    }
                }
            }
            Err(e) => {
                panic!("30-second test generation failed: {}", e);
            }
        }
    }
}
