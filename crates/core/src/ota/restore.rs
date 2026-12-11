// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use super::codec;
use super::payload::{Extent, Manifest, OpKind, Operation, PartitionUpdate, extents_bytes};
use super::range::{ByteRange, RangeReader, RangeSource, merge_ranges};
use crate::source::content;

pub const MERGE_GAP: u64 = 256 * 1024;
const UNIT_BYTES: u64 = 4 * 1024 * 1024;
const WORKERS: usize = 4;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    pub unit_bytes: u64,
    pub workers: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            unit_bytes: UNIT_BYTES,
            workers: WORKERS,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub payload_offset: u64,
    pub data_start: u64,
    pub payload_size: u64,
    pub tuning: Tuning,
}

pub struct Plan<'a> {
    pub partition: &'a PartitionUpdate,
    pub size: u64,
    pub hash: [u8; 32],
}

pub fn plan<'a>(
    manifest: &Manifest,
    partition: &'a PartitionUpdate,
    layout: Layout,
) -> Result<Plan<'a>> {
    let name = &partition.name;
    let unsupported = partition.unsupported_operations();
    if !unsupported.is_empty() {
        bail!(
            "{name} uses {} operations: this looks like an incremental OTA, only full OTA packages are supported",
            unsupported.join(", ")
        );
    }
    let size = partition
        .size
        .with_context(|| format!("{name}: the manifest has no partition size"))?;
    let hash: [u8; 32] = partition
        .hash
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("{name}: the manifest has no sha256 for the partition"))?;
    let block = u64::from(manifest.block_size);
    let limit = size.div_ceil(block) * block;
    let data_room = layout.payload_size - layout.data_start;
    for (index, op) in partition.operations.iter().enumerate() {
        let kind = op.kind().expect("unsupported operations were rejected");
        let end = extents_end(&op.dst_extents, block)
            .with_context(|| format!("{name}: operation {index}"))?;
        if end > limit {
            bail!("{name}: operation {index} writes past the end of the partition");
        }
        if kind.has_data() {
            if op.dst_extents.is_empty() || op.data_length == 0 {
                bail!("{name}: operation {index} has no data or no destination");
            }
            if op
                .data_offset
                .checked_add(op.data_length)
                .is_none_or(|data_end| data_end > data_room)
            {
                bail!("{name}: operation {index} reads past the end of the payload");
            }
            if op.data_sha256.len() != 32 && !op.data_sha256.is_empty() {
                bail!("{name}: operation {index} has a malformed data hash");
            }
        }
    }
    Ok(Plan {
        partition,
        size,
        hash,
    })
}

fn extents_end(extents: &[Extent], block: u64) -> Result<u64> {
    let mut end = 0u64;
    for extent in extents {
        let stop = extent
            .start_block
            .checked_add(extent.num_blocks)
            .and_then(|blocks| blocks.checked_mul(block))
            .context("extent overflows")?;
        end = end.max(stop);
    }
    Ok(end)
}

struct Group<'a> {
    range: ByteRange,
    ops: Vec<&'a Operation>,
}

fn groups<'a>(partition: &'a PartitionUpdate, gap: u64, done: &HashSet<u64>) -> Vec<Group<'a>> {
    let mut ops: Vec<&Operation> = partition
        .operations
        .iter()
        .filter(|op| op.kind().is_some_and(OpKind::has_data) && !done.contains(&op.data_offset))
        .collect();
    ops.sort_by_key(|op| op.data_offset);
    let ranges: Vec<ByteRange> = ops
        .iter()
        .map(|op| ByteRange {
            start: op.data_offset,
            end: op.data_offset + op.data_length,
        })
        .collect();
    let mut groups: Vec<Group<'a>> = merge_ranges(&ranges, gap)
        .into_iter()
        .map(|range| Group {
            range,
            ops: Vec::new(),
        })
        .collect();
    let mut index = 0;
    for op in ops {
        while groups[index].range.end <= op.data_offset {
            index += 1;
        }
        groups[index].ops.push(op);
    }
    groups
}

pub fn download_estimate(partition: &PartitionUpdate) -> u64 {
    groups(partition, MERGE_GAP, &HashSet::new())
        .iter()
        .map(|g| g.range.len())
        .sum()
}

pub struct Restored {
    pub sha256: String,
}

pub fn restore(
    source: &dyn RangeSource,
    layout: Layout,
    block_size: u32,
    plan: &Plan<'_>,
    output: &Path,
) -> Result<Restored> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        &format!("{} image", plan.partition.name),
        |step| {
            let name = &plan.partition.name;
            let journal = output.with_extension("progress");
            let resumable = fs::metadata(output).is_ok_and(|meta| meta.len() == plan.size);
            let done = if resumable {
                read_journal(&journal)
            } else {
                HashSet::new()
            };
            if !done.is_empty() {
                crate::infra::progress::note(&format!(
                    "{name}: resuming after {} finished operations",
                    done.len()
                ));
            }
            match restore_ops(
                source,
                layout,
                block_size,
                plan,
                output,
                &journal,
                done.clone(),
                step,
            ) {
                Err(err) if !done.is_empty() && format!("{err:#}").contains(HASH_MISMATCH) => {
                    crate::infra::progress::note(&format!(
                        "{name}: the resumed image is wrong, starting over"
                    ));
                    restore_ops(
                        source,
                        layout,
                        block_size,
                        plan,
                        output,
                        &journal,
                        HashSet::new(),
                        step,
                    )
                }
                other => other,
            }
        },
    )
}

const HASH_MISMATCH: &str = "the restored image has sha256";

fn read_journal(path: &Path) -> HashSet<u64> {
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

#[expect(
    clippy::too_many_arguments,
    reason = "the source, the plan, the output and journal files and the resume state are separate inputs"
)]
fn restore_ops(
    source: &dyn RangeSource,
    layout: Layout,
    block_size: u32,
    plan: &Plan<'_>,
    output: &Path,
    journal: &Path,
    done_ops: HashSet<u64>,
    step: &crate::infra::progress::Step,
) -> Result<Restored> {
    let name = &plan.partition.name;
    let file = if done_ops.is_empty() {
        let file =
            File::create(output).with_context(|| format!("cannot create {}", output.display()))?;
        file.set_len(plan.size)
            .with_context(|| format!("cannot size {}", output.display()))?;
        file
    } else {
        fs::OpenOptions::new()
            .write(true)
            .open(output)
            .with_context(|| format!("cannot open {}", output.display()))?
    };
    let mut log = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(done_ops.is_empty())
        .append(!done_ops.is_empty())
        .open(journal)
        .with_context(|| format!("cannot open {}", journal.display()))?;
    let pending = groups(plan.partition, MERGE_GAP, &done_ops);
    let total: u64 = pending.iter().map(|g| g.range.len()).sum();
    let units = split_units(pending, layout.tuning.unit_bytes);
    let mut done = 0u64;
    let mut last_report = Instant::now();
    let block = u64::from(block_size);
    let mut apply = |unit: &Unit<'_>, blobs: Blobs| -> Result<()> {
        for (op, data) in unit.ops.iter().zip(blobs) {
            let kind = op.kind().expect("operations were validated");
            if !op.data_sha256.is_empty() && Sha256::digest(&data).as_slice() != op.data_sha256 {
                bail!(
                    "{name}: the data of the operation at payload offset {} does not match its sha256",
                    op.data_offset
                );
            }
            let capacity = extents_bytes(&op.dst_extents, block_size)?;
            let plain = codec::decode(kind, &data, capacity).with_context(|| {
                format!("{name}: operation at payload offset {}", op.data_offset)
            })?;
            write_extents(&file, &op.dst_extents, block, &plain, plan.size)?;
            writeln!(log, "{}", op.data_offset)
                .with_context(|| format!("cannot write {}", journal.display()))?;
        }
        done += unit.range.len();
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            step.transfer(done, Some(total));
            last_report = Instant::now();
        }
        Ok(())
    };
    fetch_units(source, layout, &units, name, &mut apply)?;
    drop(file);
    drop(log);
    let sha256 = sha256_file(output)?;
    if sha256 != content::hex(&plan.hash) {
        let _ = fs::remove_file(output);
        let _ = fs::remove_file(journal);
        bail!(
            "{name}: {HASH_MISMATCH} {sha256} but the manifest says {}",
            content::hex(&plan.hash)
        );
    }
    let _ = fs::remove_file(journal);
    Ok(Restored { sha256 })
}

struct Unit<'a> {
    range: ByteRange,
    ops: Vec<&'a Operation>,
}

fn split_units(groups: Vec<Group<'_>>, max_bytes: u64) -> Vec<Unit<'_>> {
    let mut units = Vec::new();
    for group in groups {
        let mut ops: Vec<&Operation> = Vec::new();
        let mut start = group.range.start;
        let mut end = start;
        for op in group.ops {
            let op_end = op.data_offset + op.data_length;
            if !ops.is_empty() && op_end.max(end) - start > max_bytes {
                units.push(Unit {
                    range: ByteRange { start, end },
                    ops: std::mem::take(&mut ops),
                });
                start = op.data_offset;
                end = start;
            }
            if ops.is_empty() {
                start = op.data_offset;
            }
            end = end.max(op_end);
            ops.push(op);
        }
        if !ops.is_empty() {
            units.push(Unit {
                range: ByteRange { start, end },
                ops,
            });
        }
    }
    units
}

fn fetch_unit(
    source: &dyn RangeSource,
    layout: Layout,
    unit: &Unit<'_>,
    name: &str,
) -> Result<Blobs> {
    let base = layout.payload_offset + layout.data_start;
    let mut reader = RangeReader::new(source, base + unit.range.start, unit.range.len())?;
    let mut cursor = unit.range.start;
    let mut blobs = Vec::with_capacity(unit.ops.len());
    for op in &unit.ops {
        let mut data = vec![0u8; op.data_length as usize];
        if op.data_offset < cursor {
            RangeReader::new(source, base + op.data_offset, op.data_length)?
                .read_exact(&mut data)
                .with_context(|| format!("{name}: cannot read operation data"))?;
        } else {
            io::copy(
                &mut (&mut reader).take(op.data_offset - cursor),
                &mut io::sink(),
            )
            .with_context(|| format!("{name}: cannot skip data"))?;
            reader
                .read_exact(&mut data)
                .with_context(|| format!("{name}: cannot read operation data"))?;
            cursor = op.data_offset + op.data_length;
        }
        blobs.push(data);
    }
    Ok(blobs)
}

type Blobs = Vec<Vec<u8>>;

struct Pipe {
    next_claim: usize,
    next_done: usize,
    stop: bool,
    ready: BTreeMap<usize, Result<Blobs>>,
}

fn fetch_units(
    source: &dyn RangeSource,
    layout: Layout,
    units: &[Unit<'_>],
    name: &str,
    apply: &mut dyn FnMut(&Unit<'_>, Blobs) -> Result<()>,
) -> Result<()> {
    let workers = layout.tuning.workers.clamp(1, units.len().max(1));
    let window = workers * 2;
    let pipe = Mutex::new(Pipe {
        next_claim: 0,
        next_done: 0,
        stop: false,
        ready: BTreeMap::new(),
    });
    let wake = Condvar::new();
    let lock = || pipe.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = {
                        let mut state = lock();
                        loop {
                            if state.stop || state.next_claim >= units.len() {
                                return;
                            }
                            if state.next_claim < state.next_done + window {
                                break;
                            }
                            state = wake.wait(state).unwrap_or_else(|p| p.into_inner());
                        }
                        state.next_claim += 1;
                        state.next_claim - 1
                    };
                    let result = fetch_unit(source, layout, &units[index], name);
                    lock().ready.insert(index, result);
                    wake.notify_all();
                }
            });
        }
        let outcome = (|| -> Result<()> {
            for (index, unit) in units.iter().enumerate() {
                let blobs = {
                    let mut state = lock();
                    loop {
                        if let Some(result) = state.ready.remove(&index) {
                            break result;
                        }
                        state = wake.wait(state).unwrap_or_else(|p| p.into_inner());
                    }
                }?;
                apply(unit, blobs)?;
                lock().next_done = index + 1;
                wake.notify_all();
            }
            Ok(())
        })();
        lock().stop = true;
        wake.notify_all();
        outcome
    })
}

fn write_extents(
    file: &File,
    extents: &[Extent],
    block: u64,
    data: &[u8],
    size: u64,
) -> Result<()> {
    let mut rest = data;
    for extent in extents {
        if rest.is_empty() {
            break;
        }
        let at = extent.start_block * block;
        let take = rest.len().min((extent.num_blocks * block) as usize);
        let (now, later) = rest.split_at(take);
        let writable = size.saturating_sub(at).min(now.len() as u64) as usize;
        if now[writable..].iter().any(|byte| *byte != 0) {
            bail!("data is written past the end of the partition");
        }
        if writable > 0 {
            file.write_all_at(&now[..writable], at)
                .context("cannot write the image")?;
        }
        rest = later;
    }
    if !rest.is_empty() {
        bail!("an operation has more data than its destination blocks");
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    content::sha256_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ota::payload::{HEADER_LEN, parse_header, parse_manifest};
    use crate::ota::range::MemorySource;
    use crate::ota::testutil::{Synth, SynthOp, SynthPayload};

    fn setup(synth: &Synth) -> (SynthPayload, MemorySource, Manifest, Layout) {
        let payload = synth.build();
        let header = parse_header(&payload.bytes).unwrap();
        let manifest = parse_manifest(
            &payload.bytes[HEADER_LEN as usize..(HEADER_LEN + header.manifest_size) as usize],
        )
        .unwrap();
        let layout = Layout {
            payload_offset: 0,
            tuning: Tuning::default(),
            data_start: header.data_start(),
            payload_size: payload.bytes.len() as u64,
        };
        let source = MemorySource::new(payload.bytes.clone());
        (payload, source, manifest, layout)
    }

    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/ota-restore");
        fs::create_dir_all(&dir).unwrap();
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = dir.join(format!("{id}-{name}"));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("progress"));
        path
    }

    fn run(
        synth: &Synth,
        name: &str,
    ) -> (
        Result<Restored>,
        SynthPayload,
        MemorySource,
        std::path::PathBuf,
    ) {
        let (payload, source, manifest, layout) = setup(synth);
        let partition = manifest.partition(name).unwrap();
        let out = scratch(&format!("{name}-{}.img", std::process::id()));
        let result = plan(&manifest, partition, layout)
            .and_then(|plan| restore(&source, layout, manifest.block_size, &plan, &out));
        (result, payload, source, out)
    }

    #[test]
    fn every_supported_operation_is_restored() {
        let synth = Synth::new()
            .partition(
                "boot",
                vec![
                    SynthOp::replace(0, b"0123456789ab"),
                    SynthOp::xz(3),
                    SynthOp::bz(3 + 373),
                    SynthOp::zstd(3 + 373 + 373),
                    SynthOp::zero(1200, 5),
                    SynthOp::discard(1210, 2),
                    SynthOp::xz_crc64(1220),
                ],
            )
            .partition("vendor_boot", vec![SynthOp::replace(0, b"zzzz")]);
        let (result, payload, _source, out) = run(&synth, "boot");
        let restored = result.unwrap();
        assert_eq!(fs::read(&out).unwrap(), payload.images["boot"]);
        assert_eq!(
            restored.sha256,
            content::hex(&Sha256::digest(&payload.images["boot"]))
        );
        fs::remove_file(out).unwrap();
    }

    #[test]
    fn only_the_wanted_ranges_are_read() {
        let synth = Synth::new()
            .gap(1000)
            .partition(
                "a",
                vec![
                    SynthOp::replace(0, &[1u8; 400]),
                    SynthOp::replace(100, &[2u8; 400]),
                ],
            )
            .partition("b", vec![SynthOp::replace(0, &[3u8; 4000])])
            .partition("c", vec![SynthOp::replace(0, &[4u8; 400])]);
        let (payload, source, manifest, layout) = setup(&synth);
        let partition = manifest.partition("b").unwrap();
        let out = scratch(&format!("b-{}.img", std::process::id()));
        let plan = plan(&manifest, partition, layout).unwrap();
        restore(&source, layout, manifest.block_size, &plan, &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), payload.images["b"]);
        assert_eq!(source.stats().requests, 1);
        assert_eq!(source.stats().bytes, 4000);
        assert_eq!(download_estimate(partition), 4000);
        fs::remove_file(out).unwrap();
    }

    #[test]
    fn near_operations_share_one_request() {
        let synth = Synth::new()
            .partition(
                "a",
                vec![
                    SynthOp::replace(0, &[1u8; 400]),
                    SynthOp::replace(100, &[2u8; 400]),
                ],
            )
            .partition("b", vec![SynthOp::replace(0, &[3u8; 40])]);
        let (result, _payload, source, out) = run(&synth, "a");
        result.unwrap();
        assert_eq!(source.stats().requests, 1);
        assert_eq!(source.stats().bytes, 800);
        fs::remove_file(out).unwrap();
    }

    #[test]
    fn an_interrupted_partition_resumes_where_it_stopped() {
        let synth = Synth::new().partition(
            "boot",
            vec![
                SynthOp::replace(0, &[1u8; 400]),
                SynthOp::replace(100, &[2u8; 400]),
                SynthOp::replace(200, &[3u8; 400]),
            ],
        );
        let (payload, source, manifest, layout) = setup(&synth);
        let partition = manifest.partition("boot").unwrap();
        let plan = plan(&manifest, partition, layout).unwrap();
        let out = scratch(&format!("resume-{}.img.part", std::process::id()));
        restore(&source, layout, manifest.block_size, &plan, &out).unwrap();
        let journal = out.with_extension("progress");
        assert!(!journal.exists());

        let first = partition.operations[0].data_offset;
        let second = partition.operations[1].data_offset;
        let mut image = payload.images["boot"].clone();
        image[800..].fill(0xee);
        fs::write(&out, &image).unwrap();
        fs::write(&journal, format!("{first}\n{second}\n")).unwrap();
        let before = source.stats().bytes;
        let (result, messages) = crate::infra::progress::capture(|| {
            restore(&source, layout, manifest.block_size, &plan, &out)
        });
        result.unwrap();
        assert_eq!(source.stats().bytes - before, 400);
        assert!(messages.iter().any(|m| m.contains("resuming after 2")));
        assert_eq!(fs::read(&out).unwrap(), payload.images["boot"]);
        assert!(!journal.exists());

        fs::write(&out, vec![0xeeu8; payload.images["boot"].len()]).unwrap();
        let all = partition
            .operations
            .iter()
            .map(|op| format!("{}\n", op.data_offset))
            .collect::<String>();
        fs::write(&journal, all).unwrap();
        let before = source.stats().bytes;
        let (result, messages) = crate::infra::progress::capture(|| {
            restore(&source, layout, manifest.block_size, &plan, &out)
        });
        result.unwrap();
        assert_eq!(source.stats().bytes - before, 1200);
        assert!(messages.iter().any(|m| m.contains("starting over")));
        assert_eq!(fs::read(&out).unwrap(), payload.images["boot"]);
        fs::remove_file(out).unwrap();
    }

    fn many_ops() -> Synth {
        let ops = (0..40u64)
            .map(|i| SynthOp::replace(i * 100, &[i as u8 + 1; 400]))
            .collect();
        Synth::new().partition("boot", ops)
    }

    #[test]
    fn units_are_downloaded_in_parallel_and_applied_in_order() {
        let (payload, source, manifest, mut layout) = setup(&many_ops());
        layout.tuning = Tuning {
            unit_bytes: 1000,
            workers: 3,
        };
        let partition = manifest.partition("boot").unwrap();
        let plan = plan(&manifest, partition, layout).unwrap();
        let out = scratch("parallel.img.part");
        restore(&source, layout, manifest.block_size, &plan, &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), payload.images["boot"]);
        assert_eq!(source.stats().requests, 20);
        assert_eq!(source.stats().bytes, 40 * 400);
        fs::remove_file(out).unwrap();
    }

    #[test]
    fn a_failure_in_one_unit_stops_the_others() {
        let synth = many_ops().tamper_op_hash("boot", 5);
        let (_, source, manifest, mut layout) = setup(&synth);
        layout.tuning = Tuning {
            unit_bytes: 1000,
            workers: 4,
        };
        let partition = manifest.partition("boot").unwrap();
        let plan = plan(&manifest, partition, layout).unwrap();
        let out = scratch("parallel-fail.img.part");
        let err = restore(&source, layout, manifest.block_size, &plan, &out)
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("does not match its sha256"));
        assert!(source.stats().requests < 20, "{}", source.stats().requests);
    }

    #[test]
    fn a_wrong_operation_hash_is_caught() {
        let synth = Synth::new()
            .partition(
                "boot",
                vec![SynthOp::replace(0, b"abcdefgh"), SynthOp::xz(2)],
            )
            .tamper_op_hash("boot", 1);
        let (result, _, _, _) = run(&synth, "boot");
        let err = format!("{:#}", result.err().unwrap());
        assert!(err.contains("does not match its sha256"), "{err}");
    }

    #[test]
    fn a_wrong_partition_hash_is_caught_and_the_file_removed() {
        let synth = Synth::new()
            .partition("boot", vec![SynthOp::replace(0, b"abcdefgh")])
            .tamper_partition_hash("boot");
        let (result, _, _, out) = run(&synth, "boot");
        let err = format!("{:#}", result.err().unwrap());
        assert!(err.contains("manifest says"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn incremental_operations_are_refused() {
        let synth = Synth::new().partition(
            "system",
            vec![SynthOp::replace(0, b"abcd"), SynthOp::raw(4, 1, 1)],
        );
        let (result, _, source, _) = run(&synth, "system");
        let err = format!("{:#}", result.err().unwrap());
        assert!(err.contains("incremental OTA"), "{err}");
        assert!(err.contains("SOURCE_COPY"), "{err}");
        assert_eq!(source.stats().requests, 0);
    }

    #[test]
    fn corrupt_compressed_data_and_overlong_output_fail() {
        let synth = Synth::new().partition("boot", vec![SynthOp::xz(0)]);
        let (payload, source, mut manifest, layout) = setup(&synth);
        manifest.partitions[0].operations[0].dst_extents[0].num_blocks = 10;
        let plan = plan(&manifest, &manifest.partitions[0], layout).unwrap();
        let out = scratch(&format!("overlong-{}.img", std::process::id()));
        let err = restore(&source, layout, manifest.block_size, &plan, &out)
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("expands to more"), "{err:#}");
        drop(payload);
        let _ = fs::remove_file(out);
    }

    #[test]
    fn operations_outside_the_payload_or_partition_are_refused() {
        let synth = Synth::new().partition("boot", vec![SynthOp::replace(0, b"abcdefgh")]);
        let (_, _, mut manifest, layout) = setup(&synth);
        manifest.partitions[0].operations[0].data_offset = 1 << 40;
        assert!(plan(&manifest, &manifest.partitions[0], layout).is_err());
        let (_, _, mut manifest, layout) = setup(&synth);
        manifest.partitions[0].operations[0].dst_extents[0].start_block = 100;
        assert!(plan(&manifest, &manifest.partitions[0], layout).is_err());
        let (_, _, mut manifest, layout) = setup(&synth);
        manifest.partitions[0].hash.clear();
        assert!(plan(&manifest, &manifest.partitions[0], layout).is_err());
    }
}
