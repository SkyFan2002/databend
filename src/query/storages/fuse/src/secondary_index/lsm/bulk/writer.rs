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
use std::time::Instant;

use databend_common_catalog::table::Table;
use databend_common_catalog::table_context::TableContext;
use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_common_expression::BlockMetaInfo;
use databend_common_expression::BlockMetaInfoDowncast;
use databend_common_expression::Column;
use databend_common_expression::DataBlock;
use databend_common_expression::local_block_meta_serde;
use databend_common_expression::types::binary::BinaryColumnBuilder;
use databend_common_pipeline::core::Pipeline;
use databend_common_pipeline_transforms::AccumulatingTransform;
use databend_common_pipeline_transforms::AsyncAccumulatingTransform;
use databend_common_pipeline_transforms::TransformPipelineHelper;
use databend_common_pipeline_transforms::traits::SortSpiller;
use opendal::Operator;
use parking_lot::Mutex;

use super::super::MERGE_CHECK_INTERVAL;
use super::super::build::encode_sst;
use super::super::invalid;
use super::super::manifest::SstMeta;
use super::super::serialize;
use super::super::sst::Builder;
use super::super::sst::SST_BYTES;
use super::BulkLayout;
use super::Report;
use super::binary;
use super::bucket::Bucket;
use super::bucket::decode;
use super::scan::range_id;
use crate::FuseTable;
use crate::operations::current_node_memory_budget;
use crate::secondary_index::check_index_aborting;

impl BulkLayout {
    pub fn build_writer(
        self: &Arc<Self>,
        ctx: Arc<dyn TableContext>,
        table: Arc<dyn Table>,
        spiller: impl SortSpiller,
        pipeline: &mut Pipeline,
    ) -> Result<()> {
        let partition = self.partition(&ctx.get_cluster().local_id)?;
        let buckets: Vec<_> = (partition..=self.cuts.len())
            .step_by(self.nodes.len())
            .map(|i| {
                Mutex::new(Pending {
                    bucket: Bucket::default(),
                    remaining: self.direct.get(i).copied(),
                })
            })
            .collect();
        let budget = current_node_memory_budget(&ctx, 60, 1)?;
        let threads = ctx.get_settings().get_max_threads()? as usize;
        let writers = threads.min(buckets.len()).min(budget / (2 << 30)).max(1);
        // One third for resident fragment pages, one third for the sort
        // arrays, the remainder for builders, read-ahead and uploads.
        let resident = if self.direct.is_empty() {
            buckets.len()
        } else {
            buckets.len().min(pipeline.output_len())
        };
        let page_size = (budget / 3 / resident.max(1)).min(256 << 20);
        let slot = budget / 3 / writers;
        if slot == 0 || page_size == 0 {
            return Err(ErrorCode::MemoryExceedsLimit(
                "No memory available for SECONDARY index writer",
            ));
        }
        let report = Arc::new(Mutex::new(Report {
            attempt: self.attempt,
            partition,
            ..Default::default()
        }));
        let shared = Arc::new(Shared {
            layout: self.clone(),
            partition,
            buckets,
            page_size,
            collectors: AtomicUsize::new(pipeline.output_len()),
            report: report.clone(),
            start: Instant::now(),
            spill: ctx.get_enable_sort_spill(),
            force: ctx.get_settings().get_force_sort_data_spill()?,
        });
        pipeline.add_accumulating_transformer(|| Collect {
            shared: shared.clone(),
            spiller: spiller.clone(),
        });
        // The last collector releases all shuffled ranges. Redistribute
        // even when the pipeline already has the right number of lanes.
        pipeline.resize(writers, true)?;
        pipeline.add_accumulating_transformer(|| Restore {
            ctx: ctx.clone(),
            spiller: spiller.clone(),
            slot,
            spill: shared.spill,
        });
        pipeline.add_accumulating_transformer(|| Write {
            ctx: ctx.clone(),
            table: table.clone(),
            layout: self.clone(),
            report: report.clone(),
            spiller: spiller.clone(),
            limit: (slot / 2).clamp(1, 4 * SST_BYTES),
        });
        let operator = FuseTable::try_from_table(table.as_ref())?.get_operator();
        pipeline.add_async_accumulating_transformer(|| Upload {
            ctx: ctx.clone(),
            operator: operator.clone(),
            report: report.clone(),
        });
        pipeline.resize(1, false)?;
        pipeline.add_accumulating_transformer(|| Complete(report.clone()));
        Ok(())
    }
}

struct Pending {
    bucket: Bucket,
    remaining: Option<usize>,
}

struct Shared {
    layout: Arc<BulkLayout>,
    partition: usize,
    buckets: Vec<Mutex<Pending>>,
    page_size: usize,
    collectors: AtomicUsize,
    report: Arc<Mutex<Report>>,
    start: Instant,
    spill: bool,
    force: bool,
}

struct Collect<S> {
    shared: Arc<Shared>,
    spiller: S,
}

#[derive(Debug)]
struct RangeTask {
    base: Option<u64>,
    bucket: Bucket,
}
local_block_meta_serde!(RangeTask);
#[typetag::serde(name = "secondary_index_range")]
impl BlockMetaInfo for RangeTask {}

impl RangeTask {
    fn take(mut data: DataBlock) -> Result<Self> {
        data.take_meta()
            .and_then(Self::downcast_from)
            .ok_or_else(|| invalid("missing bulk load range"))
    }
}

impl<S: SortSpiller> Collect<S> {
    fn task(&self, range: usize, mut bucket: Bucket) -> Result<DataBlock> {
        if self.shared.spill && self.shared.force {
            bucket.spill(&self.spiller)?;
        }
        Ok(DataBlock::empty_with_meta(Box::new(RangeTask {
            base: self.shared.layout.compact_base(range),
            bucket,
        })))
    }
}

impl<S: SortSpiller> AccumulatingTransform for Collect<S> {
    const NAME: &'static str = "SecondaryIndexCollect";
    fn transform(&mut self, data: DataBlock) -> Result<Vec<DataBlock>> {
        let s = &self.shared;
        let l = &s.layout;
        let pressure = s.spill && self.spiller.memory_settings().check_spill();
        let mut tasks = Vec::new();
        for row in binary(&data, 0)?.iter() {
            let range = range_id(row)?;
            let (seq, rows, keys) = decode(&row[4..])?;
            if seq < l.first || seq - l.first >= l.count {
                return Err(invalid("bulk load block out of range"));
            }
            let Some(range) = range else {
                let mut report = s.report.lock();
                if !keys.is_empty() || !report.scanned.insert(seq) {
                    return Err(invalid("invalid or duplicate scan completion"));
                }
                report.postings = report
                    .postings
                    .checked_add(rows as u64)
                    .ok_or_else(|| invalid("posting count overflow"))?;
                continue;
            };
            if range > l.cuts.len() || l.worker(range) != s.partition || rows == 0 {
                return Err(invalid("misrouted bulk load fragment"));
            }
            let bucket = &s.buckets[range / l.nodes.len()];
            let mut guard = bucket.lock();
            guard.bucket.push(&row[4..], rows);
            if s.spill
                && (guard.bucket.buffered() >= s.page_size
                    || pressure && guard.bucket.buffered() >= 1 << 20)
            {
                let data = guard.bucket.take_page();
                drop(guard);
                let path = self.spiller.spill(vec![data])?;
                guard = bucket.lock();
                guard.bucket.add_spill(path);
            }
            // Count a fragment only after its spill is visible. Another
            // lane may still be uploading a page from the same range.
            if let Some(left) = &mut guard.remaining {
                *left = left
                    .checked_sub(1)
                    .ok_or_else(|| invalid("unexpected clustered fragment"))?;
                if *left == 0 {
                    let ready = std::mem::take(&mut guard.bucket);
                    drop(guard);
                    tasks.push(self.task(range, ready)?);
                }
            }
        }
        Ok(tasks)
    }

    fn on_finish(&mut self, output: bool) -> Result<Vec<DataBlock>> {
        let s = &self.shared;
        if !output || s.collectors.fetch_sub(1, Ordering::AcqRel) != 1 {
            return Ok(vec![]);
        }
        s.report.lock().scan_ms = s.start.elapsed().as_millis() as u64;
        let mut tasks = Vec::new();
        for (i, b) in s.buckets.iter().enumerate() {
            let mut pending = b.lock();
            if pending.remaining.is_some_and(|n| n != 0) {
                return Err(invalid("incomplete clustered range"));
            }
            if !pending.bucket.is_empty() {
                let range = s.partition + i * s.layout.nodes.len();
                tasks.push(self.task(range, std::mem::take(&mut pending.bucket))?);
            }
        }
        Ok(tasks)
    }
}

// Split a range that outgrew its sample before allocating its sort array.
// Downstream backpressure limits the number of encoded files in flight.
struct Restore<S> {
    ctx: Arc<dyn TableContext>,
    spiller: S,
    slot: usize,
    spill: bool,
}

impl<S: SortSpiller> AccumulatingTransform for Restore<S> {
    const NAME: &'static str = "SecondaryIndexRestore";
    fn transform(&mut self, data: DataBlock) -> Result<Vec<DataBlock>> {
        let RangeTask { base, bucket } = RangeTask::take(data)?;
        let mut pending = vec![bucket];
        let mut tasks = Vec::new();
        while let Some(bucket) = pending.pop() {
            if self.spill && bucket.footprint(base.is_some()) > self.slot {
                let children = bucket.split(
                    &self.spiller,
                    base.is_some(),
                    (self.slot / 8).clamp(1, 32 << 20),
                    &|| check_index_aborting(self.ctx.as_ref()),
                )?;
                pending.extend(children);
                continue;
            }
            tasks.push(DataBlock::empty_with_meta(Box::new(RangeTask {
                base,
                bucket,
            })));
        }
        Ok(tasks)
    }
}

#[derive(Debug)]
struct Encoded(SstMeta, Vec<u8>);
local_block_meta_serde!(Encoded);
#[typetag::serde(name = "secondary_index_sst")]
impl BlockMetaInfo for Encoded {}

struct Write<S> {
    ctx: Arc<dyn TableContext>,
    table: Arc<dyn Table>,
    layout: Arc<BulkLayout>,
    report: Arc<Mutex<Report>>,
    spiller: S,
    limit: usize,
}

impl<S: SortSpiller> AccumulatingTransform for Write<S> {
    const NAME: &'static str = "SecondaryIndexWrite";
    fn transform(&mut self, data: DataBlock) -> Result<Vec<DataBlock>> {
        let RangeTask { base, bucket } = RangeTask::take(data)?;
        let table = FuseTable::try_from_table(self.table.as_ref())?;
        let check = || check_index_aborting(self.ctx.as_ref());
        let mut files = Vec::new();
        let mut seal = |b: &mut Builder| {
            let (file, data) = encode_sst(b, table, self.layout.write, check)?;
            files.push(DataBlock::empty_with_meta(Box::new(Encoded(file, data))));
            Ok::<_, ErrorCode>(())
        };
        let mut builder = Builder::default();
        let mut key = Vec::new();
        let mut count = 0usize;
        let duplicates =
            bucket.sorted(&self.spiller, base, self.layout.first, &check, |k, seq| {
                if count.is_multiple_of(MERGE_CHECK_INTERVAL) {
                    check()?;
                }
                count += 1;
                if key != k {
                    if !key.is_empty() {
                        builder.finish_posting(&key)?;
                        if builder.needs_flush(self.limit) {
                            seal(&mut builder)?;
                        }
                    }
                    key.clear();
                    key.extend_from_slice(k);
                }
                builder.push_seq(seq);
                Ok(())
            })?;
        if !key.is_empty() {
            builder.finish_posting(&key)?;
            seal(&mut builder)?;
        }
        self.report.lock().duplicates += duplicates as u64;
        Ok(files)
    }
}

struct Upload {
    ctx: Arc<dyn TableContext>,
    operator: Operator,
    report: Arc<Mutex<Report>>,
}

#[async_trait::async_trait]
impl AsyncAccumulatingTransform for Upload {
    const NAME: &'static str = "SecondaryIndexUpload";
    async fn transform(&mut self, mut data: DataBlock) -> Result<Option<DataBlock>> {
        let Encoded(file, bytes) = data
            .take_meta()
            .and_then(Encoded::downcast_from)
            .ok_or_else(|| invalid("missing encoded secondary index file"))?;
        check_index_aborting(self.ctx.as_ref())?;
        self.operator.write(&file.location.0, bytes).await?;
        self.report.lock().files.push(file);
        Ok(None)
    }
}

struct Complete(Arc<Mutex<Report>>);
impl AccumulatingTransform for Complete {
    const NAME: &'static str = "SecondaryIndexComplete";
    fn transform(&mut self, _: DataBlock) -> Result<Vec<DataBlock>> {
        Err(invalid("unexpected upload output"))
    }
    fn on_finish(&mut self, output: bool) -> Result<Vec<DataBlock>> {
        if !output {
            return Ok(vec![]);
        }
        let report = serialize(&*self.0.lock())?;
        Ok(vec![DataBlock::new_from_columns(vec![Column::Binary(
            BinaryColumnBuilder::repeat(&report, 1).build(),
        )])])
    }
}
