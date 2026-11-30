//! Merge several sorted streams into one, newest version of each key first.
//!
//! Reads and compaction both need this. Sources are given newest first; when two
//! sources hold the same key, the earlier source wins and the others are skipped.
//! Deletion markers come through as `None` so the caller decides what they mean.
//! The same merge runs backwards over sources sorted in descending key order.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::{Op, Result};

pub type Source<'a> = Box<dyn Iterator<Item = Result<Op>> + 'a>;

/// The head of one source: its key, the source's rank, and the value.
struct Head {
    key: Vec<u8>,
    source: usize,
    value: Option<Vec<u8>>,
    descending: bool,
}

impl Ord for Head {
    /// The heap pops the greatest head: the key that comes next in the merge's
    /// direction, and for equal keys the newest source.
    fn cmp(&self, other: &Head) -> Ordering {
        let by_key = if self.descending { self.key.cmp(&other.key) } else { other.key.cmp(&self.key) };
        by_key.then(other.source.cmp(&self.source))
    }
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Head) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head {
    fn eq(&self, other: &Head) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Head {}

pub struct MergeIter<'a> {
    sources: Vec<Source<'a>>,
    /// The next entry of each live source, next key first, then newest source first.
    heap: BinaryHeap<Head>,
    descending: bool,
    primed: bool,
    failed: bool,
}

impl<'a> MergeIter<'a> {
    /// Merge sources that each yield keys in ascending order.
    pub fn new(sources: Vec<Source<'a>>) -> MergeIter<'a> {
        MergeIter { heap: BinaryHeap::with_capacity(sources.len()), sources, descending: false, primed: false, failed: false }
    }

    /// Merge sources that each yield keys in descending order. The output is descending too.
    pub fn new_rev(sources: Vec<Source<'a>>) -> MergeIter<'a> {
        MergeIter { descending: true, ..MergeIter::new(sources) }
    }

    fn pull(&mut self, source: usize) -> Result<()> {
        if let Some(entry) = self.sources[source].next() {
            let (key, value) = entry?;
            self.heap.push(Head { key, source, value, descending: self.descending });
        }
        Ok(())
    }

    fn step(&mut self) -> Result<Option<Op>> {
        if !self.primed {
            self.primed = true;
            for source in 0..self.sources.len() {
                self.pull(source)?;
            }
        }
        let Some(Head { key, source, value, .. }) = self.heap.pop() else {
            return Ok(None);
        };
        self.pull(source)?;
        while self.heap.peek().is_some_and(|next| next.key == key) {
            let older = self.heap.pop().unwrap().source;
            self.pull(older)?;
        }
        Ok(Some((key, value)))
    }
}

impl Iterator for MergeIter<'_> {
    type Item = Result<Op>;

    fn next(&mut self) -> Option<Result<Op>> {
        if self.failed {
            return None;
        }
        match self.step() {
            Ok(entry) => entry.map(Ok),
            Err(err) => {
                self.failed = true;
                Some(Err(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    fn source(entries: &[(&str, Option<&str>)]) -> Source<'static> {
        let owned: Vec<Result<Op>> = entries.iter().map(|(k, v)| Ok((k.as_bytes().to_vec(), v.map(|v| v.as_bytes().to_vec())))).collect();
        Box::new(owned.into_iter())
    }

    fn collect(iter: MergeIter) -> Vec<(String, Option<String>)> {
        iter.map(|entry| {
            let (key, value) = entry.unwrap();
            (String::from_utf8(key).unwrap(), value.map(|v| String::from_utf8(v).unwrap()))
        })
        .collect()
    }

    fn pair(key: &str, value: Option<&str>) -> (String, Option<String>) {
        (key.to_string(), value.map(str::to_string))
    }

    #[test]
    fn output_is_sorted_and_the_newest_source_wins() {
        let merged = MergeIter::new(vec![
            source(&[("b", Some("new")), ("d", None)]),
            source(&[("a", Some("1")), ("b", Some("old")), ("c", Some("3"))]),
            source(&[("b", Some("oldest")), ("d", Some("4")), ("e", Some("5"))]),
        ]);
        assert_eq!(
            collect(merged),
            vec![pair("a", Some("1")), pair("b", Some("new")), pair("c", Some("3")), pair("d", None), pair("e", Some("5"))]
        );
    }

    #[test]
    fn a_descending_merge_is_the_ascending_one_reversed() {
        let sources = [
            vec![("b", Some("new")), ("d", None)],
            vec![("a", Some("1")), ("b", Some("old")), ("c", Some("3"))],
            vec![("b", Some("oldest")), ("d", Some("4")), ("e", Some("5"))],
        ];
        let mut forward = collect(MergeIter::new(sources.iter().map(|entries| source(entries)).collect()));
        forward.reverse();
        let reversed: Vec<Vec<(&str, Option<&str>)>> = sources.iter().map(|entries| entries.iter().rev().copied().collect()).collect();
        let backward = collect(MergeIter::new_rev(reversed.iter().map(|entries| source(entries)).collect()));
        assert_eq!(backward, forward);
        assert_eq!(backward[1], pair("d", None), "the newest source still wins");
        assert_eq!(backward[3], pair("b", Some("new")));
    }

    #[test]
    fn empty_and_missing_sources_are_fine() {
        assert_eq!(collect(MergeIter::new(vec![])), vec![]);
        assert_eq!(collect(MergeIter::new(vec![source(&[]), source(&[("a", Some("1"))]), source(&[])])), vec![pair("a", Some("1"))]);
    }

    #[test]
    fn an_error_from_a_source_ends_the_merge() {
        let broken: Source =
            Box::new(vec![Ok((b"b".to_vec(), Some(b"2".to_vec()))), Err(Error::Corruption("bad block".into()))].into_iter());
        let mut merged = MergeIter::new(vec![source(&[("a", Some("1")), ("c", Some("3"))]), broken]);
        assert_eq!(merged.next().unwrap().unwrap().0, b"a");
        assert!(matches!(merged.next(), Some(Err(Error::Corruption(_)))));
        assert!(merged.next().is_none());
    }
}
