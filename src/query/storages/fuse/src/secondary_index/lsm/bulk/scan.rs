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

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use databend_common_base::base::Progress;
use databend_common_catalog::table::Table;
use databend_common_catalog::table_context::TableContext;
use databend_common_exception::Result;
use databend_common_expression::BlockMetaInfo;
use databend_common_expression::BlockMetaInfoDowncast;
use databend_common_expression::Column;
use databend_common_expression::DataBlock;
use databend_common_expression::local_block_meta_serde;
use databend_common_expression::types::NumberColumn;
use databend_common_expression::types::binary::BinaryColumnBuilder;
use databend_common_pipeline::core::Pipeline;
use databend_common_pipeline::sources::AsyncSource;
use databend_common_pipeline::sources::AsyncSourcer;
use databend_common_pipeline_transforms::AccumulatingTransform;
use databend_common_pipeline_transforms::TransformPipelineHelper;
use parking_lot::Mutex;

use super::super::build::IndexBlock;
use super::super::build::Keys;
use super::super::build::read_column;
use super::super::invalid;
use super::BulkLayout;
use super::BulkPlan;
use crate::FuseTable;
use crate::operations::current_node_memory_budget;
use crate::secondary_index::check_index_aborting;
use crate::secondary_index::run_index_task;

#[derive(Debug)]
enum Input {
    Sample(Keys),
    Column(u64, Column, bool),
}
local_block_meta_serde!(Input);
#[typetag::serde(name = "secondary_index_column")]
impl BlockMetaInfo for Input {}

struct Scan {
    ctx: Arc<dyn TableContext>,
    table: Arc<dyn Table>,
    column: u32,
    blocks: Arc<Vec<IndexBlock>>,
    next: Arc<AtomicUsize>,
    replay: Arc<Mutex<Vec<Keys>>>,
}

impl BulkPlan {
    pub fn build_scan(
        &self,
        ctx: Arc<dyn TableContext>,
        table: Arc<dyn Table>,
        pipeline: &mut Pipeline,
    ) -> Result<()> {
        let blocks = self
            .shards
            .get(&ctx.get_cluster().local_id)
            .ok_or_else(|| invalid("missing bulk load shard"))?;
        let budget = current_node_memory_budget(&ctx, 60, 1)?;
        let max_rows = blocks
            .iter()
            .map(|b| b.meta.row_count as usize)
            .max()
            .unwrap_or_default()
            .max(1);
        let threads = (ctx.get_settings().get_max_threads()? as usize)
            .saturating_mul(2)
            .min(64)
            .min(blocks.len() + self.replay.lock().len())
            .min(budget / max_rows.saturating_mul(192))
            .max(1);
        let next = Arc::new(AtomicUsize::new(0));
        let progress = Arc::new(Progress::create());
        pipeline.add_source(
            |out| {
                AsyncSourcer::create(progress.clone(), out, Scan {
                    ctx: ctx.clone(),
                    table: table.clone(),
                    column: self.layout.column_id,
                    blocks: blocks.clone(),
                    next: next.clone(),
                    replay: self.replay.clone(),
                })
            },
            threads,
        )?;
        let fences = self
            .layout
            .uint64
            .then(|| {
                self.layout
                    .cuts
                    .iter()
                    .map(|key| integer(key))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        pipeline.add_accumulating_transformer(|| Partition {
            layout: self.layout.clone(),
            fences: fences.clone(),
        });
        Ok(())
    }
}

#[async_trait::async_trait]
impl AsyncSource for Scan {
    const NAME: &'static str = "SecondaryIndexScan";
    // The local hand-off carries a decoded column or a sample in block metadata.
    const SKIP_EMPTY_DATA_BLOCK: bool = false;

    async fn generate(&mut self) -> Result<Option<DataBlock>> {
        let sample = self.replay.lock().pop();
        let input = if let Some(keys) = sample {
            Input::Sample(keys)
        } else {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(block) = self.blocks.get(i).cloned() else {
                return Ok(None);
            };
            let ctx = self.ctx.clone();
            let table = self.table.clone();
            let column = self.column;
            run_index_task(async move {
                check_index_aborting(ctx.as_ref())?;
                let base = FuseTable::try_from_table(table.as_ref())?;
                // NDV is only a cost hint. The range sort always removes
                // duplicate (key, block) pairs even if this estimate is wrong.
                let high_ndv = block
                    .meta
                    .col_stats
                    .get(&column)
                    .and_then(|s| s.distinct_of_values)
                    .is_some_and(|n| n >= block.meta.row_count - block.meta.row_count / 8);
                Ok(Input::Column(
                    block.seq,
                    read_column(ctx, base, column, block).await?,
                    high_ndv,
                ))
            })
            .await?
        };
        Ok(Some(DataBlock::empty_with_meta(Box::new(input))))
    }
}

// Each row carries one (range, block sequence, count) header followed by
// the keys. A reserved range number carries the independent input count.
const COMPLETION: u32 = u32::MAX;
pub(super) fn range_id(frame: &[u8]) -> Result<Option<usize>> {
    let id = u32::from_le_bytes(
        frame
            .get(..4)
            .ok_or_else(|| invalid("short fragment"))?
            .try_into()
            .unwrap(),
    );
    Ok((id != COMPLETION).then_some(id as usize))
}

fn key_offset(value: u64, base: u64) -> Result<[u8; 4]> {
    let delta = value
        .checked_sub(base)
        .ok_or_else(|| invalid("key below compact range"))?;
    Ok(u32::try_from(delta)?.to_be_bytes())
}

fn header(out: &mut BinaryColumnBuilder, id: u32, seq: u64, count: usize) -> Result<()> {
    out.data.extend(id.to_le_bytes());
    out.data.extend(seq.to_le_bytes());
    out.data.extend(u32::try_from(count)?.to_le_bytes());
    Ok(())
}

pub(super) fn integer(key: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(key.strip_prefix(&[1])?.try_into().ok()?))
}

impl BulkLayout {
    // Two finite fences prove that both offsets fit in a single u64 at
    // restore. NULL and wide domains use canonical keys.
    pub(super) fn compact_base(&self, range: usize) -> Option<u64> {
        if !self.uint64 || self.count > 1 << 32 {
            return None;
        }
        let lo = if range == 0 {
            self.domain?.0
        } else {
            integer(&self.cuts[range - 1])?
        };
        let hi = if let Some(cut) = self.cuts.get(range) {
            integer(cut)?.checked_sub(1)?
        } else {
            self.domain?.1
        };
        (hi.checked_sub(lo)? <= u64::from(u32::MAX)).then_some(lo)
    }
}

struct Partition {
    layout: Arc<BulkLayout>,
    fences: Option<Vec<u64>>,
}

impl Partition {
    fn encoded(&self, keys: Keys, out: &mut BinaryColumnBuilder) -> Result<()> {
        let n = keys.offsets.len() - 1;
        let mut start = 0;
        while start < n {
            let range = self.layout.range(keys.key(start));
            let mut end = start + 1;
            while end < n
                && self
                    .layout
                    .cuts
                    .get(range)
                    .is_none_or(|cut| keys.key(end) < cut.as_slice())
            {
                end += 1;
            }
            header(out, range as u32, keys.seq, end - start)?;
            if let Some(base) = self.layout.compact_base(range) {
                for i in start..end {
                    let value =
                        integer(keys.key(i)).ok_or_else(|| invalid("invalid UInt64 sample"))?;
                    out.data.extend(key_offset(value, base)?);
                }
            } else {
                for i in start..end {
                    let key = keys.key(i);
                    out.data.push(key.len() as u8);
                    out.data.extend(key);
                }
            }
            out.commit_row();
            start = end;
        }
        header(out, COMPLETION, keys.seq, n)
    }

    // Count first and scatter into a single flat allocation. A high-NDV
    // block never needs a local sort or a Vec allocation for each range.
    fn integers(
        &self,
        seq: u64,
        values: &[u64],
        fences: &[u64],
        out: &mut BinaryColumnBuilder,
    ) -> Result<()> {
        let mut bins = vec![(0usize, None); fences.len() + 1];
        let mut routes = Vec::with_capacity(values.len());
        for &v in values {
            let i = fences.partition_point(|&cut| cut <= v);
            bins[i].0 += 1;
            routes.push(i as u32);
        }
        out.data.reserve(values.len() * 4 + bins.len() * 16);
        for (i, (offset, base)) in bins.iter_mut().enumerate() {
            let n = *offset;
            if n == 0 {
                continue;
            }
            header(out, i as u32, seq, n)?;
            *base = self.layout.compact_base(i);
            *offset = out.data.len();
            out.data
                .resize(*offset + n * if base.is_some() { 4 } else { 10 }, 0);
            out.commit_row();
        }
        for (&v, route) in values.iter().zip(routes) {
            let (offset, base) = &mut bins[route as usize];
            if let Some(base) = *base {
                out.data[*offset..*offset + 4].copy_from_slice(&key_offset(v, base)?);
                *offset += 4;
            } else {
                out.data[*offset..*offset + 2].copy_from_slice(&[9, 1]);
                out.data[*offset + 2..*offset + 10].copy_from_slice(&v.to_be_bytes());
                *offset += 10;
            }
        }
        header(out, COMPLETION, seq, values.len())
    }
}

impl AccumulatingTransform for Partition {
    const NAME: &'static str = "SecondaryIndexPartition";
    fn transform(&mut self, mut block: DataBlock) -> Result<Vec<DataBlock>> {
        let input = block
            .take_meta()
            .and_then(Input::downcast_from)
            .ok_or_else(|| invalid("missing bulk scan input"))?;
        let mut out = BinaryColumnBuilder::with_capacity(self.layout.cuts.len() + 2, 0);
        match input {
            Input::Sample(keys) => self.encoded(keys, &mut out)?,
            Input::Column(seq, col, high_ndv) => {
                if let Some(fences) = &self.fences
                    && !matches!(&col, Column::Nullable(c) if c.validity().null_count() > 0)
                    && let Column::Number(NumberColumn::UInt64(values)) = col.remove_nullable()
                {
                    if high_ndv {
                        self.integers(seq, &values, fences, &mut out)?;
                    } else {
                        let mut values = values.to_vec();
                        values.sort_unstable();
                        values.dedup();
                        self.integers(seq, &values, fences, &mut out)?;
                    }
                } else {
                    self.encoded(Keys::from_column(seq, &col)?, &mut out)?;
                }
            }
        }
        out.commit_row();
        Ok(vec![DataBlock::new_from_columns(vec![Column::Binary(
            out.build(),
        )])])
    }
}
