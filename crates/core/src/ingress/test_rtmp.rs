use super::listen;
use crate::ingress::{ConnectionInfo, spawn_pipeline};
use crate::overseer::test_overseer::TestOverseer;
use bytes::Bytes;
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ClientSession, ClientSessionConfig, ClientSessionEvent, ClientSessionResult,
    PublishRequestType, StreamMetadata,
};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CLIP: &[u8] = include_bytes!("testdata/publish.flv");
const AUDIO: u8 = 8;
const VIDEO: u8 = 9;
const CHUNK_SIZE: usize = 128;

struct Tag {
    kind: u8,
    timestamp: u32,
    data: Vec<u8>,
}

fn clip_tags() -> Vec<Tag> {
    let mut rest = &CLIP[13..];
    let mut tags = vec![];
    while rest.len() > 11 {
        let length = u32::from_be_bytes([0, rest[1], rest[2], rest[3]]) as usize;
        let timestamp = u32::from_be_bytes([rest[7], rest[4], rest[5], rest[6]]);
        if rest[0] == AUDIO || rest[0] == VIDEO {
            tags.push(Tag {
                kind: rest[0],
                timestamp,
                data: rest[11..11 + length].to_vec(),
            });
        }
        rest = &rest[11 + length + 4..];
    }
    tags
}

fn chunks(tag: &Tag) -> Vec<Vec<u8>> {
    let csid = if tag.kind == AUDIO { 4 } else { 6 };
    tag.data
        .chunks(CHUNK_SIZE)
        .enumerate()
        .map(|(i, data)| {
            let mut chunk = vec![];
            if i == 0 {
                chunk.push(csid);
                chunk.extend_from_slice(&tag.timestamp.to_be_bytes()[1..]);
                chunk.extend_from_slice(&(tag.data.len() as u32).to_be_bytes()[1..]);
                chunk.push(tag.kind);
                chunk.extend_from_slice(&1u32.to_le_bytes());
            } else {
                chunk.push(0b1100_0000 | csid);
            }
            chunk.extend_from_slice(data);
            chunk
        })
        .collect()
}

fn whole_messages(tags: &[Tag]) -> Vec<u8> {
    tags.iter().flat_map(chunks).flatten().collect()
}

fn audio_inside_video_messages(tags: &[Tag]) -> Vec<u8> {
    let mut wire = vec![];
    let mut waiting: Vec<Vec<u8>> = vec![];
    let mut interleaved = 0;
    for tag in tags {
        let tag_chunks = chunks(tag);
        if tag.kind == AUDIO && tag.data.len() > 2 {
            waiting.extend(tag_chunks);
            continue;
        }
        let splits = tag.kind == VIDEO && tag_chunks.len() > 1;
        for (i, chunk) in tag_chunks.into_iter().enumerate() {
            wire.extend(chunk);
            if splits && i == 0 {
                interleaved += waiting.len();
                wire.extend(waiting.drain(..).flatten());
            }
        }
    }
    wire.extend(waiting.into_iter().flatten());
    assert!(
        interleaved > 50,
        "only {interleaved} audio chunks interleaved"
    );
    wire
}

struct Publisher {
    socket: TcpStream,
    session: ClientSession,
}

impl Publisher {
    fn connect(port: u16, key: &str) -> Self {
        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut handshake = Handshake::new(PeerType::Client);
        socket
            .write_all(&handshake.generate_outbound_p0_and_p1().unwrap())
            .unwrap();
        let mut buf = [0; 4096];
        let leftover = loop {
            let n = socket.read(&mut buf).unwrap();
            assert!(n > 0, "server closed the connection in the handshake");
            match handshake.process_bytes(&buf[..n]).unwrap() {
                HandshakeProcessResult::InProgress { response_bytes } => {
                    socket.write_all(&response_bytes).unwrap()
                }
                HandshakeProcessResult::Completed {
                    response_bytes,
                    remaining_bytes,
                } => {
                    socket.write_all(&response_bytes).unwrap();
                    break remaining_bytes;
                }
            }
        };
        let mut config = ClientSessionConfig::new();
        config.chunk_size = CHUNK_SIZE as u32;
        let (session, results) = ClientSession::new(config).unwrap();
        let mut publisher = Self { socket, session };
        publisher.handle(results);
        let results = publisher.session.handle_input(&leftover).unwrap();
        publisher.handle(results);
        let request = publisher.session.request_connection("live".to_string());
        publisher.handle(vec![request.unwrap()]);
        publisher.wait_for(ClientSessionEvent::ConnectionRequestAccepted);
        let request = publisher
            .session
            .request_publishing(key.to_string(), PublishRequestType::Live);
        publisher.handle(vec![request.unwrap()]);
        publisher.wait_for(ClientSessionEvent::PublishRequestAccepted);
        let mut metadata = StreamMetadata::new();
        metadata.video_codec_id = Some(7);
        metadata.audio_codec_id = Some(10);
        let packet = publisher.session.publish_metadata(&metadata).unwrap();
        publisher.handle(vec![packet]);
        publisher
    }

    fn handle(&mut self, results: Vec<ClientSessionResult>) -> Vec<ClientSessionEvent> {
        let mut events = vec![];
        for result in results {
            match result {
                ClientSessionResult::OutboundResponse(p) => {
                    self.socket.write_all(&p.bytes).unwrap()
                }
                ClientSessionResult::RaisedEvent(e) => events.push(e),
                ClientSessionResult::UnhandleableMessageReceived(_) => {}
            }
        }
        events
    }

    fn wait_for(&mut self, wanted: ClientSessionEvent) {
        let mut buf = [0; 4096];
        loop {
            let n = self.socket.read(&mut buf).unwrap();
            assert!(n > 0, "server closed the connection before {wanted:?}");
            let results = self
                .session
                .handle_input(&Bytes::copy_from_slice(&buf[..n]));
            if self.handle(results.unwrap()).contains(&wanted) {
                return;
            }
        }
    }
}

struct Server {
    overseer: Arc<TestOverseer>,
    port: u16,
    shutdown: CancellationToken,
    _out: tempfile::TempDir,
    _runtime: Runtime,
}

impl Server {
    fn start() -> Self {
        let runtime = Runtime::new().unwrap();
        let out = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let overseer = Arc::new(TestOverseer::default());
        let shutdown = CancellationToken::new();
        runtime.spawn(listen(
            out.path().to_string_lossy().to_string(),
            format!("rtmp://127.0.0.1:{port}").parse().unwrap(),
            overseer.clone(),
            overseer.clone(),
            shutdown.clone(),
        ));
        wait_until("the listener is up", || {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        Self {
            overseer,
            port,
            shutdown,
            _out: out,
            _runtime: runtime,
        }
    }

    fn has_ended(&self, key: &str) -> bool {
        self.overseer.ended.lock().unwrap().iter().any(|k| k == key)
    }

    fn segments(&self, key: &str) -> usize {
        let segments = self.overseer.segments.lock().unwrap();
        segments.get(key).copied().unwrap_or(0)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out waiting until {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn publisher_interleaving_audio_into_video_messages_streams_normally() {
    let server = Server::start();
    let tags = clip_tags();
    let mut whole = Publisher::connect(server.port, "whole");
    whole.socket.write_all(&whole_messages(&tags)).unwrap();
    drop(whole);
    let mut interleaved = Publisher::connect(server.port, "interleaved");
    interleaved
        .socket
        .write_all(&audio_inside_video_messages(&tags))
        .unwrap();
    drop(interleaved);

    wait_until("both streams end", || {
        server.has_ended("whole") && server.has_ended("interleaved")
    });

    assert!(server.segments("whole") > 0);
    assert_eq!(server.segments("interleaved"), server.segments("whole"));
}

#[test]
fn broken_chunks_end_that_stream_and_leave_the_other_running() {
    let server = Server::start();
    let tags = clip_tags();
    let (first, second) = tags.split_at(tags.len() / 2);
    let mut healthy = Publisher::connect(server.port, "healthy");
    healthy.socket.write_all(&whole_messages(first)).unwrap();

    let mut broken = Publisher::connect(server.port, "broken");
    broken.socket.write_all(&whole_messages(&tags)).unwrap();
    broken.socket.write_all(&[0b1100_0000 | 40]).unwrap();
    wait_until("the broken stream ends", || server.has_ended("broken"));

    assert!(!server.has_ended("healthy"));
    let before = server.segments("healthy");
    healthy.socket.write_all(&whole_messages(second)).unwrap();
    drop(healthy);
    wait_until("the healthy stream ends", || server.has_ended("healthy"));
    assert!(server.segments("healthy") > before);
}

struct PanicsAfter {
    data: &'static [u8],
}

impl Read for PanicsAfter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        assert!(!self.data.is_empty(), "reader panicked on purpose");
        self.data.read(buf)
    }
}

fn run_pipeline_to_end(overseer: Arc<TestOverseer>, reader: PanicsAfter) {
    let runtime = Runtime::new().unwrap();
    let out = tempfile::tempdir().unwrap();
    let info = ConnectionInfo {
        id: Uuid::new_v4(),
        endpoint: "test".to_string(),
        ip_addr: "test".to_string(),
        app_name: "live".to_string(),
        key: "panics".to_string(),
    };
    spawn_pipeline(
        runtime.handle().clone(),
        info,
        out.path().to_path_buf(),
        overseer.clone(),
        overseer,
        Box::new(reader),
        None,
        None,
    )
    .unwrap()
    .join()
    .expect("the panic escaped the pipeline");
}

#[test]
fn panic_in_the_ingress_reader_ends_only_that_stream() {
    let overseer = Arc::new(TestOverseer::default());

    run_pipeline_to_end(overseer.clone(), PanicsAfter { data: CLIP });

    assert_eq!(*overseer.ended.lock().unwrap(), ["panics"]);
    assert!(overseer.segments.lock().unwrap()["panics"] > 0);
}

#[test]
fn panic_in_the_pipeline_still_ends_the_stream_once() {
    let overseer = Arc::new(TestOverseer {
        panic_on_start: true,
        ..Default::default()
    });

    run_pipeline_to_end(overseer.clone(), PanicsAfter { data: CLIP });

    assert_eq!(overseer.ended.lock().unwrap().len(), 1);
}
