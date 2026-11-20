//! The write-ahead log: every batch is appended here before it touches the memtable.
//!
//! A record is `length u32 | crc32 u32 | payload`. The payload is one batch:
//! `count u32`, then for each operation a kind byte (1 = put, 0 = delete), the key,
//! and for puts the value.
//!
//! One batch is one record, so a batch is atomic: after a crash it is either
//! wholly in the log or not there. Replay stops at the first record that is cut
//! short or fails its checksum. That record is where the power went out.

use crate::util::{crc32, put_bytes, put_u32, Cursor};
use crate::Op;

pub fn encode(ops: &[Op]) -> Vec<u8> {
    let mut payload = Vec::new();
    put_u32(&mut payload, ops.len() as u32);
    for (key, value) in ops {
        match value {
            Some(value) => {
                payload.push(1);
                put_bytes(&mut payload, key);
                put_bytes(&mut payload, value);
            }
            None => {
                payload.push(0);
                put_bytes(&mut payload, key);
            }
        }
    }
    let mut record = Vec::with_capacity(payload.len() + 8);
    put_u32(&mut record, payload.len() as u32);
    put_u32(&mut record, crc32(&payload));
    record.extend_from_slice(&payload);
    record
}

/// Decode every intact batch from the front of a log file.
pub fn replay(data: &[u8]) -> Vec<Vec<Op>> {
    let mut batches = Vec::new();
    let mut cursor = Cursor::new(data);
    while let (Some(len), Some(crc)) = (cursor.u32(), cursor.u32()) {
        let Some(payload) = cursor.take(len as usize) else { break };
        if crc32(payload) != crc {
            break;
        }
        let Some(batch) = decode(payload) else { break };
        batches.push(batch);
    }
    batches
}

fn decode(payload: &[u8]) -> Option<Vec<Op>> {
    let mut cursor = Cursor::new(payload);
    let count = cursor.u32()?;
    let mut ops = Vec::with_capacity(count.min(1 << 16) as usize);
    for _ in 0..count {
        let kind = cursor.u8()?;
        let key = cursor.bytes()?.to_vec();
        let value = match kind {
            1 => Some(cursor.bytes()?.to_vec()),
            0 => None,
            _ => return None,
        };
        ops.push((key, value));
    }
    (cursor.remaining() == 0).then_some(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(key: &str, value: &str) -> Op {
        (key.as_bytes().to_vec(), Some(value.as_bytes().to_vec()))
    }

    fn del(key: &str) -> Op {
        (key.as_bytes().to_vec(), None)
    }

    fn log() -> (Vec<u8>, Vec<Vec<Op>>) {
        let batches = vec![vec![put("a", "1")], vec![put("b", "2"), del("a"), put("", "")], vec![del("zzz")]];
        (batches.iter().flat_map(|b| encode(b)).collect(), batches)
    }

    #[test]
    fn batches_round_trip_in_order() {
        let (data, batches) = log();
        assert_eq!(replay(&data), batches);
        assert_eq!(replay(&[]), Vec::<Vec<Op>>::new());
    }

    #[test]
    fn every_truncation_yields_a_prefix_of_whole_batches() {
        let (data, batches) = log();
        let boundaries: Vec<usize> = batches
            .iter()
            .scan(0, |at, b| {
                *at += encode(b).len();
                Some(*at)
            })
            .collect();
        for cut in 0..data.len() {
            let whole = boundaries.iter().filter(|&&end| end <= cut).count();
            assert_eq!(replay(&data[..cut]), batches[..whole], "cut at byte {cut}");
        }
    }

    #[test]
    fn a_flipped_bit_stops_replay_at_that_record() {
        let (data, batches) = log();
        let first = encode(&batches[0]).len();
        for at in first..first + encode(&batches[1]).len() {
            let mut damaged = data.clone();
            damaged[at] ^= 0x01;
            let got = replay(&damaged);
            assert!(got.len() <= 1 || got[..1] == batches[..1], "damage at byte {at} leaked past the checksum");
            assert_eq!(got.first(), Some(&batches[0]));
            assert!(got.len() == 1, "damage at byte {at} was not detected");
        }
    }

    #[test]
    fn a_tail_of_zeros_is_not_a_record() {
        // A zeroed header claims an empty payload, and the checksum of nothing is zero,
        // so the checksum alone would accept it. The payload has to hold a batch.
        let (mut data, batches) = log();
        data.extend_from_slice(&[0; 64]);
        assert_eq!(replay(&data), batches);
        assert_eq!(replay(&[0; 8]), Vec::<Vec<Op>>::new());
    }

    #[test]
    fn garbage_after_the_log_is_ignored() {
        let (mut data, batches) = log();
        data.extend_from_slice(&[0xAB; 37]);
        assert_eq!(replay(&data), batches);
    }
}
