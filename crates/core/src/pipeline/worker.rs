use crate::egress::{Egress, EgressResult};
use crate::overseer::Overseer;
use crate::pipeline::PipelinePlugin;
use crate::pipeline::work_queue::{
    QueueItem, WorkReceiver, WorkSender, host_free_memory, work_queue,
};
use crate::variant::VariantStream;
use anyhow::{Result, anyhow, bail};
use ffmpeg_rs_raw::ffmpeg_sys_the_third::{
    AV_NOPTS_VALUE, AVCodecID, AVPictureType, AVPixelFormat, av_get_pix_fmt_name, av_rescale_q,
};
use ffmpeg_rs_raw::{AudioFifo, AvFrameRef, AvPacketRef, Encoder, Resample, Scaler, rstr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Handle;
use tracing::{error, info, trace, warn};
use uuid::Uuid;

/// Maximum number of consecutive processing errors before the worker thread
/// gives up. A permanently broken encoder/muxer would otherwise spin forever,
/// logging errors while the client keeps streaming with no output produced.
/// Exiting closes the work channel which causes the pipeline to fail cleanly.
const MAX_CONSECUTIVE_ERRORS: u32 = 60;

#[derive(Clone)]
pub enum WorkerThreadCommand {
    /// Scale/resample and Encode a frame
    EncodeFrame { frame: AvFrameRef },
    /// Save a thumbnail from a given frame
    SaveThumbnail { frame: AvFrameRef, dst: PathBuf },
    /// Send packets to the egress'
    MuxPacket { packet: AvPacketRef },
    /// Flush worker thread for shutdown
    Flush,
}

impl QueueItem for WorkerThreadCommand {
    fn droppable_bytes(&self) -> Option<u64> {
        match self {
            Self::EncodeFrame { frame } | Self::SaveThumbnail { frame, .. } if frame.width > 0 => {
                Some(
                    frame
                        .buf
                        .iter()
                        .filter(|b| !b.is_null())
                        .map(|b| unsafe { (**b).size as u64 })
                        .sum(),
                )
            }
            _ => None,
        }
    }
}

pub(crate) fn queue_depth(variants: &[VariantStream]) -> usize {
    variants
        .iter()
        .filter_map(|v| match v {
            VariantStream::Video(v) => Some(v.gop as usize),
            VariantStream::CopyVideo(v) => Some(v.fps.ceil() as usize),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .max(1)
}

/// A pipeline worker thread handles all the frames/packets for a specific variant
pub struct PipelineWorkerThread {
    pipeline_id: Uuid,
    handle: Handle,

    variant: VariantStream,
    scaler: Option<Scaler>,
    encoder: Option<Encoder>,
    resampler: Option<(Resample, AudioFifo)>,

    egress: Arc<Mutex<Vec<Box<dyn Egress>>>>,
    overseer: Arc<dyn Overseer>,
    plugin: Option<Arc<dyn PipelinePlugin>>,

    work_queue_tx: Option<WorkSender<WorkerThreadCommand>>,
    work_queue_rx: WorkReceiver<WorkerThreadCommand>,

    did_flush: bool,

    /// PTS (in encoder timebase) of the last forced keyframe. Keyframes are
    /// forced on MEDIA TIME rather than relying on the encoder's frame-count
    /// gop_size: the frame-count GOP is derived from ingress-reported fps which
    /// is frequently wrong (FLV metadata), stretching real keyframe intervals
    /// and with them HLS segment durations / LL-HLS independent-part spacing.
    last_forced_keyframe_pts: Option<i64>,
}

impl PipelineWorkerThread {
    pub(crate) fn sender(&mut self) -> Option<WorkSender<WorkerThreadCommand>> {
        self.work_queue_tx.take()
    }

    fn generate_thumbnail(&self, frame: AvFrameRef, dst_pic: PathBuf) -> Result<()> {
        let thumb_start = Instant::now();

        let encoder = unsafe {
            Encoder::new(AVCodecID::WEBP)?
                .with_height(frame.height)
                .with_width(frame.width)
                .with_pix_fmt(AVPixelFormat::YUV420P)
                .open(None)?
        };

        // use scaler to convert pixel format if not YUV420P
        if frame.format != AVPixelFormat::YUV420P.0 as i32 {
            let mut sw = Scaler::new();
            let new_frame = sw.process_frame(
                &frame,
                frame.width as _,
                frame.height as _,
                AVPixelFormat::YUV420P,
            )?;
            encoder.save_picture(&new_frame, dst_pic.to_str().unwrap())?;
        } else {
            encoder.save_picture(&frame, dst_pic.to_str().unwrap())?;
        };

        let thumb_duration = thumb_start.elapsed();
        info!(
            "Saved thumb ({}ms) to: {}",
            thumb_duration.as_millis(),
            dst_pic.display(),
        );
        let block_on_start = Instant::now();
        if let Err(e) = self.handle.block_on(self.overseer.on_thumbnail(
            &self.pipeline_id,
            frame.width as _,
            frame.height as _,
            &dst_pic,
        )) {
            warn!("Failed to handle on_thumbnail: {}", e);
        }
        crate::metrics::record_thumbnail_generation_time(thumb_duration);
        crate::metrics::record_block_on_thumbnail(block_on_start.elapsed());
        Ok(())
    }

    fn egress_packets(&self, packets: Vec<AvPacketRef>) -> Result<()> {
        let mut egress = self.egress.lock().expect("egress lock poisoned");
        let mut results = vec![];
        let var_id = self.variant.id();
        for pkt in packets {
            for eg in egress.iter_mut() {
                trace!(
                    "EGRESS PKT: var={}, idx={}, pts={}, dts={}, dur={}",
                    &var_id, pkt.stream_index, pkt.pts, pkt.dts, pkt.duration
                );
                let er = eg.process_pkt(pkt.clone(), &var_id)?;
                results.push(er);
            }
        }
        drop(egress);
        self.handle_egress_results(results);
        Ok(())
    }

    fn handle_egress_results(&self, results: Vec<EgressResult>) {
        if results.is_empty() {
            return;
        }
        // Process reset results and notify overseer of deleted segments
        let block_on_start = Instant::now();
        self.handle.block_on(async {
            for result in results {
                if let EgressResult::Segments { created, deleted } = result
                    && let Err(e) = self
                        .overseer
                        .on_segments(&self.pipeline_id, &created, &deleted)
                        .await
                {
                    error!("Failed to notify overseer of deleted segments: {e}");
                }
            }
        });
        crate::metrics::record_block_on_egress_results(block_on_start.elapsed());
    }

    fn scale_encode_frame(&mut self, frame: AvFrameRef) -> Result<()> {
        if let Some(s) = &mut self.scaler {
            let vv = match &self.variant {
                VariantStream::Video(v) => v,
                _ => bail!("Tried to scale/encode a frame for the wrong stream type"),
            };
            trace!(
                "FRAME->SCALER: var={}, pts={}, pkt_dts={}, duration={}, tb={}/{}",
                vv.id,
                frame.pts,
                frame.pkt_dts,
                frame.duration,
                frame.time_base.num,
                frame.time_base.den
            );

            let Ok(pix_fmt) = vv.pixel_format_id() else {
                bail!("Could not scale frame without pixel_format for {}", vv.id);
            };
            let new_frame = s.process_frame(&frame, vv.width, vv.height, unsafe {
                std::mem::transmute(pix_fmt)
            })?;

            self.encode_mux_frame(Some(new_frame))?;
        } else {
            self.encode_mux_frame(Some(frame))?;
        }
        Ok(())
    }

    fn encode_mux_frame(&mut self, mut frame: Option<AvFrameRef>) -> Result<()> {
        let Some(e) = &mut self.encoder else {
            bail!("Tried to encode a frame without and encoder setup!");
        };

        // before encoding frame, rescale timestamps
        if let Some(frame) = frame.as_mut() {
            let enc_ctx = e.codec_context();

            if frame.width != 0
                && frame.format != unsafe { (*enc_ctx).pix_fmt }.0
                && self.scaler.is_none()
            {
                warn!(
                    "A scaler was automatically configured because the pixel format \
                    of the frame was different to what the encoder expected! \
                    {} != {}",
                    unsafe { rstr!(av_get_pix_fmt_name(std::mem::transmute(frame.format))) },
                    unsafe { rstr!(av_get_pix_fmt_name((*enc_ctx).pix_fmt)) }
                );
                let sc = Scaler::new();
                self.scaler.replace(sc);
                return self.scale_encode_frame(frame.clone());
            }
            frame.pict_type = AVPictureType::NONE;
            frame.pts = unsafe { av_rescale_q(frame.pts, frame.time_base, (*enc_ctx).time_base) };

            // Time-based keyframe forcing for video variants (see field docs)
            if let VariantStream::Video(v) = &self.variant
                && frame.pts != AV_NOPTS_VALUE
            {
                // target keyframe interval in seconds; gop is fps*2 by default so
                // this evaluates to the intended interval even when the reported
                // fps doesn't match the real delivered frame rate
                let kf_secs = if v.fps > 0.0 {
                    v.gop as f64 / v.fps as f64
                } else {
                    2.0
                };
                let tb = unsafe { (*enc_ctx).time_base };
                let kf_ticks = if tb.num > 0 && tb.den > 0 {
                    (kf_secs * tb.den as f64 / tb.num as f64) as i64
                } else {
                    (kf_secs * 90_000.0) as i64
                };
                match self.last_forced_keyframe_pts {
                    Some(last) if frame.pts - last < kf_ticks => {}
                    _ => {
                        frame.pict_type = AVPictureType::I;
                        self.last_forced_keyframe_pts = Some(frame.pts);
                    }
                }
            }
            frame.pkt_dts = AV_NOPTS_VALUE;
            frame.duration =
                unsafe { av_rescale_q(frame.duration, frame.time_base, (*enc_ctx).time_base) };
            frame.time_base = unsafe { (*enc_ctx).time_base };

            trace!(
                "FRAME->ENCODER: var={}, pts={}, duration={}, tb={}/{}",
                self.variant.id(),
                frame.pts,
                frame.duration,
                frame.time_base.num,
                frame.time_base.den
            );
        }

        let packets = match e.encode_frame(frame.as_ref()) {
            Ok(pkt) => pkt,
            Err(e) => {
                if let Some(frame) = frame {
                    error!(
                        "Failed to encode frame: var={}, pts={}, duration={} {}",
                        self.variant.id(),
                        frame.pts,
                        frame.duration,
                        e
                    );
                } else {
                    error!(
                        "Failed to encode frame: var={}, flush={{true}} {}",
                        self.variant.id(),
                        e
                    );
                }
                return Err(e);
            }
        };
        trace!("ENCODER->PKTS: var={}", self.variant.id());
        self.egress_packets(packets)?;
        Ok(())
    }

    fn resample_encode_frame(&mut self, frame: Option<AvFrameRef>) -> Result<()> {
        let flush = frame.is_none();
        let frames = if let Some((r, f)) = &mut self.resampler {
            let (frame_size, sample_rate) = {
                let Some(e) = &self.encoder else {
                    bail!("Tried to encode a frame without and encoder setup!");
                };
                unsafe {
                    (
                        (*e.codec_context()).frame_size,
                        (*e.codec_context()).sample_rate,
                    )
                }
            };
            if let Some(frame) = frame {
                let resampled_frame = r.process_frame(&frame)?;
                f.buffer_frame(&resampled_frame)?;
            }
            let mut ret = vec![];
            // drain FIFO
            while let Some(mut frame) = f.get_frame(frame_size as usize)? {
                // Set correct timebase for audio (1/sample_rate)
                frame.time_base.num = 1;
                frame.time_base.den = sample_rate;
                ret.push(frame);
            }
            ret
        } else if let Some(frame) = frame {
            vec![frame]
        } else {
            vec![]
        };
        for frame in frames {
            self.encode_mux_frame(Some(frame))?;
        }
        if flush {
            self.encode_mux_frame(None)?;
        }

        Ok(())
    }

    fn process_msg(&mut self, msg: WorkerThreadCommand) -> Result<()> {
        match msg {
            WorkerThreadCommand::EncodeFrame { frame } => match &self.variant {
                VariantStream::Video(_) => {
                    self.scale_encode_frame(frame)?;
                }
                VariantStream::Audio(_) => {
                    self.resample_encode_frame(Some(frame))?;
                }
                VariantStream::Plugin { .. } => {
                    if let Some(pl) = &self.plugin {
                        pl.process_frame(frame)
                    }
                }
                v => warn!("Unexpected encode frame {}", v),
            },
            WorkerThreadCommand::SaveThumbnail { frame, dst } => {
                self.generate_thumbnail(frame, dst)?;
            }
            WorkerThreadCommand::MuxPacket { packet } => {
                self.egress_packets(vec![packet])?;
            }
            WorkerThreadCommand::Flush => {
                self.did_flush = true;
                match self.variant {
                    VariantStream::Video(_) => {
                        self.encode_mux_frame(None)?;
                    }
                    VariantStream::Audio(_) => {
                        self.resample_encode_frame(None)?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Start the worker thread, returning its join handle so the pipeline can
    /// wait for the queue to drain (Flush processed) before tearing down egress.
    pub fn run(mut self) -> Result<std::thread::JoinHandle<()>> {
        info!("Worker thread starting for variant: {}", self.variant.id());

        match std::thread::Builder::new()
            .name(format!(
                "pipeline:{}:worker:{}",
                self.pipeline_id,
                self.variant.id()
            ))
            .spawn(move || {
                let mut consecutive_errors: u32 = 0;
                loop {
                    match self.work_queue_rx.recv() {
                        Ok(msg) => {
                            if let Err(e) = self.process_msg(msg) {
                                consecutive_errors += 1;
                                error!(
                                    "Failed to process message ({}/{}): {}",
                                    consecutive_errors, MAX_CONSECUTIVE_ERRORS, e
                                );
                                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                                    error!(
                                        "Worker thread giving up after {} consecutive errors",
                                        consecutive_errors
                                    );
                                    break;
                                }
                            } else {
                                consecutive_errors = 0;
                            }
                        }
                        Err(e) => {
                            if !self.did_flush {
                                error!("Channel closed before flush command! {e}");
                            }
                            break;
                        }
                    }
                }
                info!("Worker thread terminated");
            }) {
            Ok(h) => Ok(h),
            Err(e) => bail!("Failed to start worker: {e}"),
        }
    }
}

pub struct PipelineWorkerThreadBuilder {
    pipeline_id: Option<Uuid>,
    handle: Option<Handle>,
    egress: Option<Arc<Mutex<Vec<Box<dyn Egress>>>>>,
    overseer: Option<Arc<dyn Overseer>>,
    plugin_name: Option<String>,
    plugin: Option<Arc<dyn PipelinePlugin>>,

    variant: VariantStream,
    scaler: Option<Scaler>,
    encoder: Option<Encoder>,
    resampler: Option<(Resample, AudioFifo)>,
    queue_depth: usize,
    live: bool,
}

impl PipelineWorkerThreadBuilder {
    pub fn encoder(&self) -> Option<&Encoder> {
        self.encoder.as_ref()
    }

    pub fn with_pipeline_id(mut self, pipeline_id: Uuid) -> Self {
        self.pipeline_id = Some(pipeline_id);
        self
    }

    pub fn with_handle(mut self, handle: Handle) -> Self {
        self.handle = Some(handle);
        self
    }

    pub fn with_egress(mut self, egress: Arc<Mutex<Vec<Box<dyn Egress>>>>) -> Self {
        self.egress = Some(egress);
        self
    }

    pub fn with_overseer(mut self, overseer: Arc<dyn Overseer>) -> Self {
        self.overseer = Some(overseer);
        self
    }

    pub fn with_queue(mut self, depth: usize, live: bool) -> Self {
        self.queue_depth = depth;
        self.live = live;
        self
    }

    pub fn set_plugin(&mut self, plugin: Arc<dyn PipelinePlugin>) {
        self.plugin = Some(plugin);
    }

    pub fn build(self) -> Result<PipelineWorkerThread> {
        let overseer = self.overseer.ok_or(anyhow!("Overseer not set"))?;
        let pipeline_id = self.pipeline_id.ok_or(anyhow!("Pipeline ID not set"))?;
        let (tx, rx) = work_queue(
            self.queue_depth,
            format!("pipeline {} variant {}", pipeline_id, self.variant.id()),
            self.live,
            host_free_memory,
        );

        Ok(PipelineWorkerThread {
            pipeline_id,
            handle: self.handle.ok_or(anyhow!("Handle not set"))?,
            variant: self.variant,
            scaler: self.scaler,
            encoder: self.encoder,
            resampler: self.resampler,
            egress: self.egress.ok_or(anyhow!("Egress not set"))?,
            plugin: if self.plugin_name.is_some() && self.plugin.is_none() {
                bail!("Plugin is missing")
            } else {
                self.plugin
            },
            overseer,
            work_queue_tx: Some(tx),
            work_queue_rx: rx,
            did_flush: false,
            last_forced_keyframe_pts: None,
        })
    }
}

impl TryFrom<&VariantStream> for PipelineWorkerThreadBuilder {
    type Error = anyhow::Error;
    fn try_from(value: &VariantStream) -> Result<Self, Self::Error> {
        match value {
            VariantStream::Video(v) => {
                let enc = v.create_encoder(true)?;
                Ok(Self {
                    pipeline_id: None,
                    handle: None,
                    egress: None,
                    overseer: None,
                    plugin: None,
                    plugin_name: None,
                    variant: value.clone(),
                    scaler: if v.scale_mode.is_some() {
                        Some(Scaler::default())
                    } else {
                        None
                    },
                    encoder: Some(enc),
                    resampler: None,
                    queue_depth: 1,
                    live: false,
                })
            }
            VariantStream::Audio(a) => {
                let enc = a.create_encoder(true)?;
                let fmt = unsafe { std::mem::transmute(a.sample_format_id()?) };
                let rs = Resample::new(fmt, a.sample_rate as _, a.channels as _);
                let f = AudioFifo::new(fmt, a.channels as _)?;
                Ok(Self {
                    pipeline_id: None,
                    handle: None,
                    egress: None,
                    overseer: None,
                    plugin: None,
                    plugin_name: None,
                    variant: value.clone(),
                    scaler: None,
                    encoder: Some(enc),
                    resampler: Some((rs, f)),
                    queue_depth: 1,
                    live: false,
                })
            }
            VariantStream::Subtitle { .. } => todo!(),
            VariantStream::CopyVideo(_) | VariantStream::CopyAudio(_) => Ok(Self {
                pipeline_id: None,
                handle: None,
                egress: None,
                overseer: None,
                plugin: None,
                plugin_name: None,
                variant: value.clone(),
                scaler: None,
                encoder: None,
                resampler: None,
                queue_depth: 1,
                live: false,
            }),
            VariantStream::Plugin { name, .. } => Ok(Self {
                pipeline_id: None,
                handle: None,
                egress: None,
                overseer: None,
                plugin: None,
                plugin_name: Some(name.to_string()),
                variant: value.clone(),
                scaler: None,
                encoder: None,
                resampler: None,
                queue_depth: 1,
                live: false,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress::{ConnectionInfo, IngressInfo};
    use crate::overseer::{ConnectResult, StatsType};
    use crate::pipeline::{ConfigurableEgress, PipelineConfig, PipelinePluginConfigurationResult};
    use async_trait::async_trait;
    use ffmpeg_rs_raw::ffmpeg_sys_the_third::{av_frame_alloc, av_frame_get_buffer};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    struct NoOverseer;

    #[async_trait]
    impl Overseer for NoOverseer {
        async fn check_streams(&self) -> Result<()> {
            Ok(())
        }
        async fn connect(&self, _: &ConnectionInfo) -> Result<ConnectResult> {
            bail!("not used")
        }
        async fn start_stream(
            &self,
            _: &ConnectionInfo,
            _: &IngressInfo,
        ) -> Result<PipelineConfig> {
            bail!("not used")
        }
        async fn on_segments(
            &self,
            _: &Uuid,
            _: &Vec<crate::egress::EgressSegment>,
            _: &Vec<crate::egress::EgressSegment>,
        ) -> Result<()> {
            Ok(())
        }
        async fn on_thumbnail(&self, _: &Uuid, _: usize, _: usize, _: &PathBuf) -> Result<()> {
            Ok(())
        }
        async fn on_end(&self, _: &Uuid) -> Result<()> {
            Ok(())
        }
        async fn on_update(&self, _: &Uuid) -> Result<()> {
            Ok(())
        }
        async fn on_stats(&self, _: &Uuid, _: StatsType) -> Result<()> {
            Ok(())
        }
    }

    struct StuckPlugin {
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        processed: Arc<Mutex<usize>>,
    }

    impl PipelinePlugin for StuckPlugin {
        fn id(&self) -> Uuid {
            Uuid::nil()
        }
        fn process_frame(&self, _: AvFrameRef) {
            let _ = self.release.lock().unwrap().recv();
            *self.processed.lock().unwrap() += 1;
        }
        fn get_frame(&self) -> Option<AvFrameRef> {
            None
        }
        fn configure_egress(
            &self,
            _: ConfigurableEgress,
        ) -> Result<PipelinePluginConfigurationResult> {
            bail!("not used")
        }
    }

    fn video_frame() -> AvFrameRef {
        unsafe {
            let frame = av_frame_alloc();
            (*frame).width = 1280;
            (*frame).height = 720;
            (*frame).format = AVPixelFormat::YUV420P.0 as _;
            assert_eq!(av_frame_get_buffer(frame, 0), 0);
            AvFrameRef::new(frame)
        }
    }

    #[test]
    fn live_pipeline_keeps_reading_while_a_worker_is_stuck() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (release_tx, release_rx) = channel();
        let processed = Arc::new(Mutex::new(0));
        let variant = VariantStream::Plugin {
            id: Uuid::nil(),
            src_index: 0,
            name: "stuck".to_string(),
        };
        let mut builder = PipelineWorkerThreadBuilder::try_from(&variant)
            .unwrap()
            .with_pipeline_id(Uuid::nil())
            .with_handle(runtime.handle().clone())
            .with_egress(Arc::new(Mutex::new(Vec::new())))
            .with_overseer(Arc::new(NoOverseer))
            .with_queue(8, true);
        builder.set_plugin(Arc::new(StuckPlugin {
            release: Mutex::new(release_rx),
            processed: processed.clone(),
        }));
        let mut worker = builder.build().unwrap();
        let queue = worker.sender().unwrap();
        let thread = worker.run().unwrap();

        let (done_tx, done_rx) = channel();
        std::thread::spawn(move || {
            let frame = video_frame();
            for _ in 0..100 {
                queue
                    .send(WorkerThreadCommand::EncodeFrame {
                        frame: frame.clone(),
                    })
                    .unwrap();
            }
            done_tx.send(queue).unwrap();
        });
        let queue = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pipeline thread blocked behind a stuck worker");

        drop(release_tx);
        drop(queue);
        thread.join().unwrap();
        let processed = *processed.lock().unwrap();
        assert!((8..=9).contains(&processed), "processed {processed}");
    }

    #[test]
    fn queue_depth_is_one_video_group_of_frames() {
        let video = |gop, fps| crate::variant::VideoVariant {
            gop,
            fps,
            ..Default::default()
        };
        let encoded = VariantStream::Video(video(50, 25.0));
        let copied = VariantStream::CopyVideo(video(0, 59.94));
        assert_eq!(queue_depth(std::slice::from_ref(&encoded)), 50);
        assert_eq!(queue_depth(&[encoded, copied.clone()]), 60);
        assert_eq!(queue_depth(&[copied]), 60);
        assert_eq!(queue_depth(&[]), 1);
    }

    #[test]
    fn decoded_frames_report_their_buffer_bytes() {
        let frame = video_frame();
        let bytes = WorkerThreadCommand::EncodeFrame { frame }
            .droppable_bytes()
            .unwrap();
        assert!(bytes >= 1280 * 720 * 3 / 2, "{bytes}");
    }
}
