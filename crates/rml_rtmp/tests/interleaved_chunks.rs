extern crate rml_rtmp;

use rml_rtmp::chunk_io::{ChunkDeserializationError, ChunkDeserializer};
use rml_rtmp::messages::MessagePayload;

const AUDIO: u8 = 8;
const VIDEO: u8 = 9;
const ABORT: u8 = 2;
const LARGEST_MESSAGE: usize = 0xff_ffff;

fn first_chunk(csid: u8, type_id: u8, message_length: usize, data: &[u8]) -> Vec<u8> {
    let mut chunk = vec![csid, 0, 0, 40];
    chunk.extend_from_slice(&(message_length as u32).to_be_bytes()[1..]);
    chunk.push(type_id);
    chunk.extend_from_slice(&1u32.to_le_bytes());
    chunk.extend_from_slice(data);
    chunk
}

fn next_chunk(csid: u8, data: &[u8]) -> Vec<u8> {
    let mut chunk = vec![0b1100_0000 | csid];
    chunk.extend_from_slice(data);
    chunk
}

fn messages(
    deserializer: &mut ChunkDeserializer,
    bytes: &[u8],
) -> Result<Vec<MessagePayload>, ChunkDeserializationError> {
    let mut found = vec![];
    let mut input = bytes;
    while let Some(message) = deserializer.get_next_message(input)? {
        found.push(message);
        input = &[];
    }
    Ok(found)
}

#[test]
fn audio_between_two_chunks_of_a_video_message_keeps_both_whole() {
    let video: Vec<u8> = (0..200).collect();
    let audio = [0xaf; 20];
    let mut deserializer = ChunkDeserializer::new();
    let bytes = [
        first_chunk(6, VIDEO, video.len(), &video[..128]),
        first_chunk(4, AUDIO, audio.len(), &audio),
        next_chunk(6, &video[128..]),
    ]
    .concat();

    let found = messages(&mut deserializer, &bytes).unwrap();

    assert_eq!(found.len(), 2);
    assert_eq!((found[0].type_id, &found[0].data[..]), (AUDIO, &audio[..]));
    assert_eq!((found[1].type_id, &found[1].data[..]), (VIDEO, &video[..]));
}

#[test]
fn split_audio_and_split_video_interleaved_chunk_by_chunk_keep_both_whole() {
    let video = [1; 300];
    let audio = [2; 290];
    let mut deserializer = ChunkDeserializer::new();
    let bytes = [
        first_chunk(6, VIDEO, video.len(), &video[..128]),
        first_chunk(4, AUDIO, audio.len(), &audio[..128]),
        next_chunk(6, &video[128..256]),
        next_chunk(4, &audio[128..256]),
        next_chunk(6, &video[256..]),
        next_chunk(4, &audio[256..]),
    ]
    .concat();

    let found = messages(&mut deserializer, &bytes).unwrap();

    assert_eq!(found.len(), 2);
    assert_eq!(&found[0].data[..], &video[..]);
    assert_eq!(&found[1].data[..], &audio[..]);
}

#[test]
fn chunk_size_raised_inside_a_message_reads_only_the_rest_of_it() {
    let video: Vec<u8> = (0..200).collect();
    let mut deserializer = ChunkDeserializer::new();
    let first = first_chunk(6, VIDEO, video.len(), &video[..128]);
    assert!(messages(&mut deserializer, &first).unwrap().is_empty());
    deserializer.set_max_chunk_size(60_000).unwrap();

    let found = messages(&mut deserializer, &next_chunk(6, &video[128..])).unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(&found[0].data[..], &video[..]);
}

#[test]
fn new_message_length_on_a_chunk_stream_drops_the_unfinished_message() {
    let mut deserializer = ChunkDeserializer::new();
    let bytes = [
        first_chunk(6, VIDEO, 200, &[1; 128]),
        first_chunk(6, VIDEO, 20, &[2; 20]),
    ]
    .concat();

    let found = messages(&mut deserializer, &bytes).unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(&found[0].data[..], &[2; 20]);
}

#[test]
fn abort_message_drops_the_unfinished_message_of_its_chunk_stream() {
    let mut deserializer = ChunkDeserializer::new();
    let bytes = [
        first_chunk(6, VIDEO, 200, &[1; 128]),
        first_chunk(2, ABORT, 4, &6u32.to_be_bytes()),
        first_chunk(6, VIDEO, 200, &[2; 128]),
        next_chunk(6, &[2; 72]),
    ]
    .concat();

    let found = messages(&mut deserializer, &bytes).unwrap();

    assert_eq!(found.len(), 2);
    assert_eq!(found[0].type_id, ABORT);
    assert_eq!(&found[1].data[..], &[2; 200]);
}

#[test]
fn unfinished_messages_together_stay_within_one_largest_message() {
    let mut deserializer = ChunkDeserializer::new();
    let half = LARGEST_MESSAGE / 2 + 1;
    deserializer.set_max_chunk_size(half).unwrap();
    let data = vec![0; half];
    let first = first_chunk(6, VIDEO, LARGEST_MESSAGE, &data);
    assert!(messages(&mut deserializer, &first).unwrap().is_empty());

    let second = messages(
        &mut deserializer,
        &first_chunk(7, VIDEO, LARGEST_MESSAGE, &data),
    );

    assert!(matches!(
        second,
        Err(ChunkDeserializationError::TooMuchUnfinishedPayload { .. })
    ));
}

#[test]
fn extended_timestamp_below_its_threshold_does_not_panic() {
    let mut deserializer = ChunkDeserializer::new();
    let mut bytes = first_chunk(6, VIDEO, 1, &[1]);
    bytes.extend_from_slice(&[0b0100_0000 | 6, 0xff, 0xff, 0xff, 0, 0, 1, VIDEO]);
    bytes.extend_from_slice(&5u32.to_be_bytes());
    bytes.push(2);

    let found = messages(&mut deserializer, &bytes).unwrap();

    assert_eq!(found.len(), 2);
    assert_eq!(found[1].timestamp.value, 45);
}

#[test]
fn arbitrary_chunk_bytes_never_panic() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..5_000 {
        let mut deserializer = ChunkDeserializer::new();
        for _ in 0..20 {
            let csid = 2 + (random() % 4) as u8;
            let length = (random() % 400) as usize;
            let data = vec![0; (random() % 200) as usize];
            let mut chunk = if random() % 2 == 0 {
                first_chunk(csid, AUDIO, length, &data)
            } else {
                next_chunk(csid, &data)
            };
            chunk[0] = chunk[0] & 0b0011_1111 | (random() as u8 & 0b1100_0000);
            if messages(&mut deserializer, &chunk).is_err() {
                break;
            }
        }
    }
}
