//! Merge several sorted streams into one, newest version of each key first.
//!
//! Reads and compaction both need this. Sources are given newest first; when two
//! sources hold the same key, the earlier source wins and the others are skipped.
//! Deletion markers come through as `None` so the caller decides what they mean.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::{Op, Result};

pub type Source<'a> = Box<dyn Iterator<Item = Result<Op>> + 'a>;

/// The head of one source: its key, the source's rank, and the value.
type Head = (Vec<u8>, usize, Option<Vec<u8>>);

pub struct MergeIter<'a> {
    sources: Vec<Source<'a>>,
    /// The next entry of each live source, smallest key first, then newest source first.
    heap: BinaryHeap<Reverse<Head>>,
    primed: bool,
    failed: bool,
}

impl<'a> MergeIter<'a> {
    pub fn new(sources: Vec<Source<'a>>) -> MergeIter<'a> {
        MergeIter { heap: BinaryHeap::with_capacity(sources.len()), sources, primed: false, failed: false }
    }

    fn pull(&mut self, source: usize) -> Result<()> {
        if let Some(entry) = self.sources[source].next() {
            let (key, value) = entry?;
            self.heap.push(Reverse((key, source, value)));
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
        let Some(Reverse((key, source, value))) = self.heap.pop() else {
            return Ok(None);
        };
        self.pull(source)?;
        while self.heap.peek().is_some_and(|Reverse((next, _, _))| *next == key) {
            let Reverse((_, older, _)) = self.heap.pop().unwrap();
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
