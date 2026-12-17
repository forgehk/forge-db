//! The write-ahead log: every batch is appended here before it touches the memtable.
//!
//! A record is `length u32 | crc32 u32 | payload`. The payload is one batch:
//! `count u32`, then for each operation a kind byte (1 = put, 0 = delete), the key,
//! and for puts the value.
//!
//! One batch is one record, so a batch is atomic: after a crash it is either
//! wholly in the log or not there. Replay stops at the first record that is cut
//! short or fails its checksum. After a crash that record is where the power went out.
//!
//! A record that is merely torn has nothing after it. If intact records follow the
//! bad one, the log was damaged in the middle and good writes are being dropped with
//! it. Replay cannot apply them, because a write in between is missing, but it counts
//! them so that the loss does not go unnoticed.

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

/// What a log file held.
#[derive(Debug, Default, PartialEq)]
pub struct Replay {
    /// Every intact batch from the front of the log.
    pub batches: Vec<Vec<Op>>,
    /// Bytes from the first bad record to the end of the file.
    pub dropped_bytes: usize,
    /// Intact batches found after the first bad record. They are not in `batches`.
    pub stranded_batches: usize,
}

/// Decode every intact batch from the front of a log file, and look at what follows them.
pub fn replay(data: &[u8]) -> Replay {
    let mut batches = Vec::new();
    let mut at = 0;
    while let Some((batch, len)) = record(&data[at..]) {
        batches.push(batch);
        at += len;
    }
    let rest = &data[at..];
    Replay { batches, dropped_bytes: rest.len(), stranded_batches: count_records(rest) }
}

/// Decode the record at the front of `data`. Returns its batch and its length in the file.
fn record(data: &[u8]) -> Option<(Vec<Op>, usize)> {
    let mut cursor = Cursor::new(data);
    let (len, crc) = (cursor.u32()?, cursor.u32()?);
    let payload = cursor.take(len as usize)?;
    if crc32(payload) != crc {
        return None;
    }
    Some((decode(payload)?, data.len() - cursor.remaining()))
}

/// Count the intact records in `data`, wherever they start. The damage may be in a length
/// field, so the bytes in front of a record say nothing reliable about where it begins.
///
/// A torn record whose value happens to contain a whole log record is counted too.
fn count_records(data: &[u8]) -> usize {
    let (mut at, mut found) = (0, 0);
    while at < data.len() {
        match plausible(&data[at..]).then(|| record(&data[at..])).flatten() {
            Some((_, len)) => {
                found += 1;
                at += len;
            }
            None => at += 1,
        }
    }
    found
}

/// Whether the first few fields could belong to a record. Cheap, so that searching
/// through a large value does not checksum the rest of the log at every byte.
fn plausible(data: &[u8]) -> bool {
    let first_key = || {
        let mut cursor = Cursor::new(data);
        let len = cursor.u32()? as usize;
        cursor.u32()?;
        let mut payload = Cursor::new(cursor.take(len)?);
        let count = payload.u32()?;
        let kind = payload.u8()?;
        // The smallest operation is a kind byte and the length of an empty key.
        let fits = count >= 1 && count as usize <= len / 5 && kind <= 1;
        payload.bytes().filter(|_| fits)
    };
    first_key().is_some()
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
        assert_eq!(replay(&data).batches, batches);
        assert_eq!(replay(&data).dropped_bytes, 0);
        assert_eq!(replay(&[]), Replay::default());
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
            let got = replay(&data[..cut]);
            assert_eq!(got.batches, batches[..whole], "cut at byte {cut}");
            let end = boundaries[..whole].last().copied().unwrap_or(0);
            assert_eq!(got.dropped_bytes, cut - end, "cut at byte {cut}");
            assert_eq!(got.stranded_batches, 0, "a torn tail is not damage: cut at byte {cut}");
        }
    }

    #[test]
    fn a_flipped_bit_stops_replay_at_that_record() {
        let (data, batches) = log();
        let first = encode(&batches[0]).len();
        for at in first..first + encode(&batches[1]).len() {
            let mut damaged = data.clone();
            damaged[at] ^= 0x01;
            let got = replay(&damaged).batches;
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
        assert_eq!(replay(&data).batches, batches);
        assert_eq!(replay(&[0; 8]), Replay { dropped_bytes: 8, ..Replay::default() });
    }

    #[test]
    fn garbage_after_the_log_is_ignored() {
        let (mut data, batches) = log();
        data.extend_from_slice(&[0xAB; 37]);
        assert_eq!(replay(&data).batches, batches);
    }

    #[test]
    fn intact_records_after_a_damaged_one_are_counted() {
        let (data, batches) = log();
        let ends: Vec<usize> = (1..=3).map(|n| batches[..n].iter().map(|b| encode(b).len()).sum()).collect();
        for at in 0..data.len() {
            let mut damaged = data.clone();
            damaged[at] ^= 0x01;
            let got = replay(&damaged);
            // Whichever byte is hit, lengths included, only the record holding it is unreadable.
            let hit = ends.iter().filter(|&&end| end <= at).count();
            assert_eq!(got.batches, batches[..hit], "damage at byte {at}");
            assert_eq!(got.stranded_batches, 2 - hit, "damage at byte {at}");
            assert_eq!(got.dropped_bytes, data.len() - if hit == 0 { 0 } else { ends[hit - 1] }, "damage at byte {at}");
        }
    }
}
