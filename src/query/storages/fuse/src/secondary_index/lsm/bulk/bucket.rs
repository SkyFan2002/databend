// Copyright 2021 Datafuse Labs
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

//! One bucket per logical range. A spill page packs contributions from
//! many blocks without an offset, an encoded key or a block id per posting.

use databend_common_exception::Result;
use databend_common_expression::Column;
use databend_common_expression::DataBlock;
use databend_common_expression::types::binary::BinaryColumn;
use databend_common_expression::types::binary::BinaryColumnBuilder;
use databend_common_pipeline_transforms::traits::SortSpiller;
use databend_common_pipeline_transforms::traits::SpillReader;
use roaring::RoaringTreemap;

use super::super::codec::MAX_KEY;
use super::super::codec::take;
use super::super::invalid;
use super::binary;

#[derive(Debug)]
pub(super) struct Bucket {
    buffer: BinaryColumnBuilder,
    spills: Vec<String>,
    rows: usize,
    uniform: bool,
    bytes: usize,
}

impl Default for Bucket {
    fn default() -> Self {
        Self {
            buffer: BinaryColumnBuilder::with_capacity(0, 0),
            spills: Vec::new(),
            rows: 0,
            uniform: false,
            bytes: 0,
        }
    }
}

pub(super) fn decode(mut data: &[u8]) -> Result<(u64, usize, &[u8])> {
    let seq = u64::from_le_bytes(take(&mut data, 8)?.try_into().unwrap());
    let n = u32::from_le_bytes(take(&mut data, 4)?.try_into().unwrap());
    Ok((seq, n as usize, data))
}

fn next_key<'a>(data: &mut &'a [u8], compact: bool) -> Result<&'a [u8]> {
    let len = if compact {
        4
    } else {
        take(data, 1)?[0] as usize
    };
    if len == 0 || len > MAX_KEY {
        return Err(invalid("invalid bulk key length"));
    }
    take(data, len)
}

impl Bucket {
    pub(super) fn push(&mut self, frame: &[u8], rows: usize) {
        self.buffer.put_slice(frame);
        self.buffer.commit_row();
        self.rows += rows;
        self.bytes += frame.len() + size_of::<u64>();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rows == 0
    }

    pub(super) fn buffered(&self) -> usize {
        self.buffer.memory_size().saturating_sub(size_of::<u64>())
    }

    pub(super) fn take_page(&mut self) -> DataBlock {
        let page = std::mem::replace(&mut self.buffer, BinaryColumnBuilder::with_capacity(0, 0));
        DataBlock::new_from_columns(vec![Column::Binary(page.build())])
    }

    pub(super) fn add_spill(&mut self, path: String) {
        self.spills.push(path);
    }

    pub(super) fn spill(&mut self, spiller: &impl SortSpiller) -> Result<()> {
        if !self.buffer.is_empty() {
            let data = self.take_page();
            self.add_spill(spiller.spill(vec![data])?);
        }
        Ok(())
    }

    fn pages(self, spiller: &impl SortSpiller) -> impl Iterator<Item = Result<BinaryColumn>> {
        // Keep just one read ahead. A reader owns its receive buffer.
        let mut paths = self.spills.into_iter();
        let mut next = paths.next().map(|path| spiller.reader(&path));
        std::iter::from_fn(move || {
            let reader = next.take()?;
            next = paths.next().map(|path| spiller.reader(&path));
            Some(
                reader
                    .and_then(SpillReader::read)
                    .and_then(|block| binary(&block, 0)),
            )
        })
        .chain(std::iter::once(Ok(self.buffer.build())))
    }

    pub(super) fn footprint(&self, compact: bool) -> usize {
        if self.uniform {
            0
        } else if compact {
            self.rows * size_of::<u64>()
        } else {
            self.bytes + self.rows * size_of::<(&[u8], u64)>()
        }
    }

    /// A sample can miss a dense interval. Split only that bucket, never
    /// rescan the source. A single key is indivisible and has at most one
    /// final posting per input block. Children keep the parent encoding.
    pub(super) fn split(
        self,
        spiller: &impl SortSpiller,
        compact: bool,
        page_size: usize,
        check: &impl Fn() -> Result<()>,
    ) -> Result<Vec<Self>> {
        let mut children = [Self::default(), Self::default(), Self::default()];
        let mut pivot = None;
        let mut fragments = [Vec::new(), Vec::new(), Vec::new()];
        for page in self.pages(spiller) {
            check()?;
            let page = page?;
            if pivot.is_none() {
                let mut samples = Vec::new();
                for frame in page.iter() {
                    let (_, n, mut keys) = decode(frame)?;
                    for _ in 0..n {
                        samples.push(next_key(&mut keys, compact)?);
                        if samples.len() == 4096 {
                            break;
                        }
                    }
                    if samples.len() == 4096 {
                        break;
                    }
                }
                if samples.is_empty() {
                    continue;
                }
                let mid = samples.len() / 2;
                samples.select_nth_unstable(mid);
                let key = samples[mid];
                // Send ties to the side that guarantees progress. Only
                // isolate them when every sampled key is identical.
                let ties = if samples[..mid].iter().any(|k| *k < key) {
                    2
                } else if samples[mid..].iter().any(|k| *k > key) {
                    0
                } else {
                    1
                };
                pivot = Some((key.to_vec(), ties));
            }
            let (pivot, ties) = pivot.as_ref().unwrap();
            for frame in page.iter() {
                let (seq, n, mut keys) = decode(frame)?;
                let mut counts = [0usize; 3];
                for _ in 0..n {
                    let start = keys;
                    let key = next_key(&mut keys, compact)?;
                    let child = match key.cmp(pivot) {
                        std::cmp::Ordering::Less => 0,
                        std::cmp::Ordering::Equal => *ties,
                        std::cmp::Ordering::Greater => 2,
                    };
                    counts[child] += 1;
                    fragments[child].extend_from_slice(&start[..start.len() - keys.len()]);
                }
                if !keys.is_empty() {
                    return Err(invalid("trailing bulk key bytes"));
                }
                for (child, count) in counts.into_iter().enumerate() {
                    if count == 0 {
                        continue;
                    }
                    let bytes = &mut fragments[child];
                    let b = &mut children[child];
                    b.buffer.data.extend(seq.to_le_bytes());
                    b.buffer.data.extend((count as u32).to_le_bytes());
                    b.buffer.put_slice(bytes);
                    b.buffer.commit_row();
                    b.rows += count;
                    b.bytes += bytes.len() + 20;
                    bytes.clear();
                    if b.buffered() >= page_size {
                        b.spill(spiller)?;
                    }
                }
            }
        }
        children[1].uniform = true;
        for child in &mut children {
            child.spill(spiller)?;
        }
        Ok(children.into_iter().filter(|b| b.rows != 0).collect())
    }

    /// Offsets are relative to the range and the attempt, so neither the
    /// physical key nor the durable block sequence is restricted to 32 bits.
    pub(super) fn sorted(
        self,
        spiller: &impl SortSpiller,
        base: Option<u64>,
        first: u64,
        check: &impl Fn() -> Result<()>,
        mut emit: impl FnMut(&[u8], u64) -> Result<()>,
    ) -> Result<usize> {
        let rows = self.rows;
        if self.uniform {
            // A hot key cannot be split further. Keep only its set of
            // block sequences, irrespective of the input multiplicity.
            let mut seqs = RoaringTreemap::new();
            let mut key = Vec::new();
            for page in self.pages(spiller) {
                check()?;
                for frame in page?.iter() {
                    let (seq, _, mut keys) = decode(frame)?;
                    if key.is_empty() {
                        let raw = next_key(&mut keys, base.is_some())?;
                        if let Some(lo) = base {
                            key.push(1);
                            key.extend(
                                (lo + u64::from(u32::from_be_bytes(raw.try_into().unwrap())))
                                    .to_be_bytes(),
                            );
                        } else {
                            key.extend(raw);
                        }
                    }
                    seqs.insert(seq);
                }
            }
            for seq in seqs.iter() {
                emit(&key, seq)?;
            }
            return Ok(rows - seqs.len() as usize);
        }
        let duplicates;
        if let Some(base) = base {
            let mut pairs = Vec::with_capacity(rows);
            for page in self.pages(spiller) {
                check()?;
                for frame in page?.iter() {
                    let (seq, n, keys) = decode(frame)?;
                    let delta = u32::try_from(
                        seq.checked_sub(first)
                            .ok_or_else(|| invalid("invalid block sequence"))?,
                    )?;
                    if keys.len() != n * 4 {
                        return Err(invalid("short compact fragment"));
                    }
                    pairs.extend(keys.as_chunks::<4>().0.iter().map(|&k| {
                        let value = u32::from_be_bytes(k);
                        (u64::from(value) << 32) | u64::from(delta)
                    }));
                }
            }
            if pairs.len() != rows {
                return Err(invalid("incomplete compact bucket"));
            }
            pairs.sort_unstable();
            pairs.dedup();
            duplicates = rows - pairs.len();
            let mut key = [1; 9];
            for pair in pairs {
                key[1..].copy_from_slice(&(base + (pair >> 32)).to_be_bytes());
                emit(&key, first + u64::from(pair as u32))?;
            }
        } else {
            let mut pages = Vec::new();
            for page in self.pages(spiller) {
                check()?;
                pages.push(page?);
            }
            let mut pairs = Vec::with_capacity(rows);
            for page in &pages {
                for frame in page.iter() {
                    let (seq, n, mut keys) = decode(frame)?;
                    for _ in 0..n {
                        pairs.push((next_key(&mut keys, false)?, seq));
                    }
                    if !keys.is_empty() {
                        return Err(invalid("trailing bulk key bytes"));
                    }
                }
            }
            if pairs.len() != rows {
                return Err(invalid("incomplete bucket"));
            }
            pairs.sort_unstable();
            pairs.dedup();
            duplicates = rows - pairs.len();
            for (key, seq) in pairs {
                emit(key, seq)?;
            }
        }
        Ok(duplicates)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use databend_common_pipeline_transforms::MemorySettings;
    use parking_lot::Mutex;

    use super::*;

    #[derive(Clone, Default)]
    struct Pages(Arc<Mutex<Vec<DataBlock>>>);
    struct Reader(DataBlock);

    impl SpillReader for Reader {
        fn read(self) -> Result<DataBlock> {
            Ok(self.0)
        }
    }

    impl SortSpiller for Pages {
        type Reader = Reader;

        fn spill(&self, blocks: Vec<DataBlock>) -> Result<String> {
            let mut pages = self.0.lock();
            let id = pages.len().to_string();
            pages.push(DataBlock::concat(&blocks)?);
            Ok(id)
        }

        fn reader(&self, path: &str) -> Result<Reader> {
            Ok(Reader(
                self.0.lock()[path.parse::<usize>().unwrap()].clone(),
            ))
        }

        fn memory_settings(&self) -> &MemorySettings {
            unreachable!()
        }
    }

    #[test]
    fn split_unsorted_fragments_with_a_constant_first_page() -> Result<()> {
        // Both relative offsets can occupy the full 32 bits. The first
        // spill page alone is a misleading sample of the bucket.
        let first = 1 << 35;
        let base = u64::MAX - u64::from(u32::MAX);
        let last = first + u64::from(u32::MAX);
        let pages = Pages::default();
        let mut bucket = Bucket::default();
        for (seq, values) in [(last, vec![1u32, 1]), (first, vec![u32::MAX, 1, 0, 1])] {
            let mut frame = seq.to_le_bytes().to_vec();
            frame.extend((values.len() as u32).to_le_bytes());
            for value in &values {
                frame.extend(value.to_be_bytes());
            }
            bucket.push(&frame, values.len());
            bucket.spill(&pages)?;
        }
        let mut result = Vec::new();
        let mut duplicates = 0;
        let children = bucket.split(&pages, true, 1, &|| Ok(()))?;
        assert_eq!(children.len(), 3);
        for child in children {
            duplicates += child.sorted(&pages, Some(base), first, &|| Ok(()), |k, seq| {
                result.push((super::super::scan::integer(k).unwrap(), seq));
                Ok(())
            })?;
        }
        assert_eq!(duplicates, 2);
        assert_eq!(result, [
            (base, first),
            (base + 1, first),
            (base + 1, last),
            (u64::MAX, first)
        ]);
        Ok(())
    }
}
