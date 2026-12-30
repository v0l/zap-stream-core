use crate::endpoint::EndpointConfigurator;
use crate::ingress::{BufferedReader, ConnectionInfo, setup_term_handler};
use crate::metrics::EndpointStats;
use crate::overseer::{ConnectResult, Overseer};
use crate::pipeline::{PipelineCommand, PipelineRunner};
use anyhow::{Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ServerSession, ServerSessionConfig, ServerSessionError, ServerSessionEvent, ServerSessionResult,
};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use url::Url;
use uuid::Uuid;
use xflv::errors::FlvMuxerError;
use xflv::muxer::FlvMuxer;

const MAX_MEDIA_BUFFER_SIZE: usize = 10 * 1024 * 1024; // 10MB limit

/// Maximum concurrent RTMP connections (pre- and post-publish). Each connection
/// owns an OS thread plus up to MAX_MEDIA_BUFFER_SIZE of buffering, so unbounded
/// accepts are a thread/memory exhaustion vector.
const MAX_RTMP_CONNECTIONS: usize = 256;

#[derive(PartialEq, Eq, Clone, Hash)]
struct RtmpPublishedStream(String, String);

struct RtmpClient {
    socket: TcpStream,
    socket_buf: [u8; 4096],
    buffer: BufferedReader,
    session: ServerSession,
    msg_queue: VecDeque<ServerSessionResult>,
    pub published_stream: Option<RtmpPublishedStream>,
    muxer: FlvMuxer,
    failed: bool,
    tx: UnboundedSender<PipelineCommand>,
    // Handler to accept/deny publish requests
    publish_handler: Option<Box<dyn FnMut(&str, &str) -> (bool, Option<String>) + Send + 'static>>,
}

impl RtmpClient {
    pub fn new(
        socket: TcpStream,
        tx: UnboundedSender<PipelineCommand>,
        mtx: Option<UnboundedSender<EndpointStats>>,
    ) -> Result<Self> {
        socket.set_nonblocking(false)?;
        // A read timeout ensures a silent client cannot hold the thread forever:
        // the publish-request timeout in read_until_publish_request is only checked
        // between reads, which would never complete on a fully idle socket.
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        let cfg = ServerSessionConfig::new();
        let (ses, res) = ServerSession::new(cfg)?;
        Ok(Self {
            socket,
            session: ses,
            socket_buf: [0; 4096],
            buffer: BufferedReader::new(1024 * 1024, MAX_MEDIA_BUFFER_SIZE, "RTMP", mtx),
            msg_queue: VecDeque::from(res),
            published_stream: None,
            publish_handler: None,
            muxer: FlvMuxer::new(),
            failed: false,
            tx,
        })
    }

    pub fn set_stream_dump_handle<W: Write + Send + 'static>(&mut self, dest: W) {
        self.buffer.set_dump_handle(dest);
    }

    pub fn set_publish_handler<F: FnMut(&str, &str) -> (bool, Option<String>) + Send + 'static>(
        &mut self,
        publish_handler: F,
    ) {
        self.publish_handler = Some(Box::new(publish_handler));
    }

    /// Read data until we get the publish request
    pub fn read_until_publish_request(&mut self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        let mut hs = Handshake::new(PeerType::Server);
        let mut handshake_complete = false;
        while self.published_stream.is_none() {
            if (Instant::now() - start) > timeout {
                // finish processing any messages in the queue
                self.process_msg_queue()?;
                bail!("Timed out waiting for publish request");
            }

            if let Some(r_len) = self.read_data()? {
                if r_len == 0 {
                    // finish processing any messages in the queue
                    self.process_msg_queue()?;
                    bail!("EOF while waiting for publish request");
                }
                if !handshake_complete {
                    let data = &self.socket_buf[..r_len];
                    match hs.process_bytes(data)? {
                        HandshakeProcessResult::InProgress { response_bytes } => {
                            if !response_bytes.is_empty() {
                                self.socket.write_all(&response_bytes)?;
                            }
                        }
                        HandshakeProcessResult::Completed {
                            response_bytes,
                            remaining_bytes,
                        } => {
                            if !response_bytes.is_empty() {
                                self.socket.write_all(&response_bytes)?;
                            }
                            if !remaining_bytes.is_empty() {
                                self.process_bytes(&remaining_bytes)?;
                            }
                            handshake_complete = true;
                        }
                    }
                } else {
                    self.process_socket_buf(r_len)?;
                }
            } else {
                // avoid spin loop
                sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }

    fn read_data(&mut self) -> Result<Option<usize>> {
        let r = match self.socket.read(&mut self.socket_buf) {
            Ok(r) => r,
            Err(e) => {
                return match e.kind() {
                    ErrorKind::WouldBlock => Ok(None),
                    ErrorKind::TimedOut => Ok(None),
                    ErrorKind::Interrupted => Ok(None),
                    _ => Err(anyhow::Error::new(e)),
                };
            }
        };
        if r == 0 {
            return Ok(Some(0));
        }

        Ok(Some(r))
    }

    fn process_socket_buf(&mut self, len: usize) -> Result<()> {
        let data = &self.socket_buf[..len];
        let msg = self.session.handle_input(data)?;
        if !msg.is_empty() {
            self.msg_queue.extend(msg);
        }
        self.process_msg_queue()
    }

    fn process_bytes(&mut self, data: &[u8]) -> Result<()> {
        let msg = self.session.handle_input(data)?;
        if !msg.is_empty() {
            self.msg_queue.extend(msg);
        }
        self.process_msg_queue()
    }

    fn process_msg_queue(&mut self) -> Result<()> {
        while let Some(msg) = self.msg_queue.pop_front() {
            match msg {
                ServerSessionResult::OutboundResponse(data) => {
                    self.socket.write_all(&data.bytes)?
                }
                ServerSessionResult::RaisedEvent(ev) => self.handle_event(ev)?,
                ServerSessionResult::UnhandleableMessageReceived(m) => {
                    // Log unhandleable messages for debugging
                    error!("Received unhandleable message with {} bytes", m.data.len());
                }
            }
        }
        Ok(())
    }

    fn write_flv_header(&mut self, metadata: &rml_rtmp::sessions::StreamMetadata) -> Result<()> {
        let has_video = metadata.video_codec_id.is_some();
        let has_audio = metadata.audio_codec_id.is_some();

        self.muxer
            .write_flv_header(has_audio, has_video)
            .map_err(|e| anyhow!("failed to write flv header {}", e))?;
        self.muxer
            .write_previous_tag_size(0)
            .map_err(|e| anyhow!("failed to write flv header {}", e))?;

        // Extract data from the muxer
        let data = self.muxer.writer.extract_current_bytes();
        self.buffer.add_data(&data);

        info!(
            "FLV header written with audio: {}, video: {}",
            has_audio, has_video
        );
        Ok(())
    }

    fn write_flv_tag(
        &mut self,
        tag_type: u8,
        timestamp: u32,
        data: Bytes,
    ) -> Result<(), FlvMuxerError> {
        let body_len = data.len();
        self.muxer
            .write_flv_tag_header(tag_type, body_len as _, timestamp)?;
        self.muxer.write_flv_tag_body(BytesMut::from(data))?;
        self.muxer.write_previous_tag_size((11 + body_len) as _)?;
        let flv_data = self.muxer.writer.extract_current_bytes();
        self.buffer.add_data(&flv_data);
        Ok(())
    }

    fn handle_event(&mut self, event: ServerSessionEvent) -> Result<()> {
        match event {
            ServerSessionEvent::ClientChunkSizeChanged { new_chunk_size } => {
                info!("New client chunk size: {}", new_chunk_size);
            }
            ServerSessionEvent::ConnectionRequested { request_id, .. } => {
                let mx = self.session.accept_request(request_id)?;
                self.msg_queue.extend(mx);
            }
            ServerSessionEvent::PublishStreamRequested {
                request_id,
                app_name,
                stream_key,
                mode,
            } => {
                if self.published_stream.is_some() {
                    let mx =
                        self.session
                            .reject_request(request_id, "0", "stream already published")?;
                    self.msg_queue.extend(mx);
                } else {
                    let (should_accept, msg) = if let Some(h) = &mut self.publish_handler {
                        h(&app_name, &stream_key)
                    } else {
                        (true, None)
                    };
                    if should_accept {
                        let mx = self.session.accept_request(request_id)?;
                        self.msg_queue.extend(mx);
                        self.published_stream = Some(RtmpPublishedStream(app_name, stream_key));
                    } else {
                        let msg = msg.unwrap_or("not allowed".to_string());
                        info!("Publish request was rejected for: {msg}");
                        let mx = self.session.reject_request(request_id, "0", &msg)?;
                        self.msg_queue.extend(mx);
                        self.process_msg_queue()?; // flush rejection before closing
                        self.socket.shutdown(Shutdown::Both)?;
                        bail!("Publish rejected: {msg}");
                    }
                }
            }
            ServerSessionEvent::PublishStreamFinished { .. } => {
                self.tx.send(PipelineCommand::Shutdown)?;
                info!("Stream ending");
            }
            ServerSessionEvent::StreamMetadataChanged { metadata, .. } => {
                info!("Metadata configured: {:?}", metadata);
                self.write_flv_header(&metadata)?;
            }
            ServerSessionEvent::AudioDataReceived {
                data, timestamp, ..
            } => {
                self.write_flv_tag(8, timestamp.value, data)
                    .map_err(|e| anyhow!("failed to write flv tag: {}", e))?;
            }
            ServerSessionEvent::VideoDataReceived {
                data, timestamp, ..
            } => {
                self.write_flv_tag(9, timestamp.value, data)
                    .map_err(|e| anyhow!("failed to write flv tag: {}", e))?;
            }
            ServerSessionEvent::PlayStreamRequested { request_id, .. } => {
                let mx = self
                    .session
                    .reject_request(request_id, "0", "playback not supported")?;
                self.msg_queue.extend(mx);
            }
            e => warn!("Unhandled ServerSessionEvent: {:?}", e),
        }
        Ok(())
    }
}

impl Read for RtmpClient {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Block until we have enough data to fill the buffer
        while !self.failed && self.buffer.buf.len() < buf.len() {
            match self.read_data() {
                Ok(Some(r_len)) if r_len == 0 => return Ok(self.buffer.read_buffered(buf)),
                Ok(Some(r_len)) => {
                    if let Err(e) = self.process_socket_buf(r_len) {
                        error!("Error processing bytes: {}", e);
                        self.failed = matches!(
                            e.downcast_ref(),
                            Some(ServerSessionError::ChunkDeserializationError(_))
                        );
                        // return any remaining buffered data before signalling EOF
                        return Ok(self.buffer.read_buffered(buf));
                    }
                }
                Ok(None) if !self.buffer.buf.is_empty() => {
                    // allow reading some data when there is no more data available
                    break;
                }
                Ok(None) => {
                    // no data available and nothing buffered; avoid a hot spin loop
                    sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    error!("Error reading data: {}", e);
                    self.failed = true;
                    // return any remaining buffered data before signalling EOF
                    return Ok(self.buffer.read_buffered(buf));
                }
            }
        }

        Ok(self.buffer.read_buffered(buf))
    }
}

pub async fn listen(
    out_dir: String,
    addr: Url,
    overseer: Arc<dyn Overseer>,
    endpoint_config: Arc<dyn EndpointConfigurator>,
    shutdown: CancellationToken,
) -> Result<()> {
    let binder = addr
        .socket_addrs(|| Some(3333))?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Could not parse bind address from {}", addr))?;
    let listener = TcpListener::bind(&binder).await?;

    info!("RTMP listening on: {}", &addr);
    let conn_limit = Arc::new(tokio::sync::Semaphore::new(MAX_RTMP_CONNECTIONS));
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                break;
            }
            Ok((socket, addr)) = listener.accept() => {
                let overseer = overseer.clone();
                let ep = endpoint_config.clone();
                let out_dir = PathBuf::from(out_dir.clone());

                let new_id = Uuid::new_v4();
                let shutdown = shutdown.clone();
                let handle = Handle::current();
                let (tx, rx) = unbounded_channel();
                setup_term_handler(shutdown, tx.clone());
                let permit = match conn_limit.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        warn!("RTMP connection limit reached, dropping connection from {}", addr);
                        drop(socket);
                        continue;
                    }
                };
                std::thread::Builder::new()
                    .name(format!("client:rtmp:{}", new_id))
                    .spawn(move || {
                    let _permit = permit; // hold the slot for the connection lifetime
                    if let Err(e) = socket_handler(new_id, handle, socket, addr, out_dir, overseer, ep, tx, rx) {
                        error!("Error handling RTMP socket: {}", e);
                    }
                })?;
            }
        }
    }

    info!("RTMP listener stopped.");
    Ok(())
}

fn socket_handler(
    id: Uuid,
    handle: Handle,
    socket: tokio::net::TcpStream,
    addr: SocketAddr,
    out_dir: PathBuf,
    overseer: Arc<dyn Overseer>,
    endpoint_config: Arc<dyn EndpointConfigurator>,
    tx: UnboundedSender<PipelineCommand>,
    rx: UnboundedReceiver<PipelineCommand>,
) -> Result<()> {
    let mtx = BufferedReader::stats_to_overseer(id, &handle, overseer.clone());
    let mut cc = RtmpClient::new(socket.into_std()?, tx, Some(mtx))?;
    let ip_addr = addr.to_string();
    let ov_pub = overseer.clone();
    let handle_pub = handle.clone();
    let dump_stream = Arc::new(Mutex::new(false));
    let id = Arc::new(Mutex::new(id));
    let id_pub = id.clone();
    let dump_stream_pub = dump_stream.clone();
    cc.set_publish_handler(move |app, key| {
        if app.is_empty() || key.is_empty() {
            return (false, Some("Invalid app or key".to_string()));
        }
        let info = ConnectionInfo {
            id: *id_pub.lock().unwrap(),
            endpoint: "rtmp".to_string(),
            ip_addr: ip_addr.clone(),
            app_name: app.to_string(),
            key: key.to_string(),
        };
        match handle_pub.block_on(ov_pub.connect(&info)) {
            Ok(ConnectResult::Allow {
                stream_id_override,
                enable_stream_dump,
            }) => {
                *dump_stream_pub.lock().unwrap() = enable_stream_dump;
                if let Some(o) = stream_id_override {
                    *id_pub.lock().unwrap() = o;
                }
                (true, None)
            }
            Ok(ConnectResult::Deny { reason }) => {
                warn!("Connection denied: {reason}");
                (false, Some(reason))
            }
            Err(e) => (false, Some(format!("Failed to publish stream: {}", e))),
        }
    });

    if let Err(e) = cc.read_until_publish_request(Duration::from_secs(10)) {
        bail!("Error waiting for publish request: {}", e)
    }

    let id = *id
        .lock()
        .map_err(|e| anyhow!("Failed to obtain lock: {}", e))?;
    let out_dir = out_dir.join(id.to_string());
    if !out_dir.exists() {
        std::fs::create_dir_all(&out_dir)?;
    }

    if *dump_stream
        .lock()
        .map_err(|e| anyhow!("Failed to obtain lock: {}", e))?
        && let Ok(f) = File::create(out_dir.join("stream.dump"))
    {
        cc.set_stream_dump_handle(f);
    }
    let pr = cc.published_stream.as_ref().unwrap();
    let info = ConnectionInfo {
        id,
        ip_addr: addr.to_string(),
        endpoint: "rtmp".to_string(),
        app_name: pr.0.trim().to_string(),
        key: pr.1.trim().to_string(),
    };

    let mut pl = match PipelineRunner::new(
        handle,
        out_dir,
        overseer,
        endpoint_config,
        info,
        Box::new(cc),
        None,
        Some(rx),
    ) {
        Ok(pl) => pl,
        Err(e) => {
            bail!("Failed to create PipelineRunner {}", e)
        }
    };
    pl.run();
    Ok(())
}

#[cfg(all(test, feature = "egress-hls"))]
#[path = "test_rtmp.rs"]
mod tests;
