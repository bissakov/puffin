use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context as _, anyhow};
use puffin::{
    FrameData, FrameIndex, FrameStats, FrameView, NanoSecond, Reader, Scope, ScopeCollection,
    ScopeId, Stream, UnpackedFrameData,
};

const SCHEMA_VERSION: u32 = 1;
const REPRESENTATIVE_FRAME_COUNT: usize = 5;
const TOP_SCOPE_COUNT: usize = 20;

#[derive(serde::Serialize)]
pub struct ProfileReport {
    schema_version: u32,
    summary: ReportSummary,
    selected_frames: Vec<FrameReport>,
}

#[derive(serde::Serialize)]
struct ReportSummary {
    recent_frame_count: usize,
    retained_frame_count: usize,
    frame_index_range: Option<RangeU64>,
    time_range_ns: Option<RangeI64>,
    duration_ns: DurationSummary,
    duration_ms: DurationSummaryMs,
    fastest_frame: Option<FrameSummary>,
    slowest_frame: Option<FrameSummary>,
    memory: MemorySummary,
    registered_scope_count: usize,
}

#[derive(serde::Serialize)]
struct DurationSummary {
    avg: NanoSecond,
    median: NanoSecond,
    p90: NanoSecond,
    p95: NanoSecond,
    p99: NanoSecond,
    p999: NanoSecond,
    fastest: NanoSecond,
    slowest: NanoSecond,
}

#[derive(serde::Serialize)]
struct DurationSummaryMs {
    avg: f64,
    median: f64,
    p90: f64,
    p95: f64,
    p99: f64,
    p999: f64,
    fastest: f64,
    slowest: f64,
}

#[derive(serde::Serialize)]
struct MemorySummary {
    retained_bytes: usize,
    unpacked_frame_count: usize,
}

#[derive(serde::Serialize)]
struct FrameReport {
    role: FrameRole,
    frame_index: FrameIndex,
    range_ns: RangeI64,
    duration_ns: NanoSecond,
    duration_ms: f64,
    thread_count: usize,
    scope_count: usize,
    byte_count: usize,
    threads: Vec<ThreadReport>,
    top_scopes_by_self_time: Vec<ScopeReport>,
}

#[derive(serde::Serialize)]
struct FrameSummary {
    frame_index: FrameIndex,
    duration_ns: NanoSecond,
    duration_ms: f64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum FrameRole {
    Fastest,
    Slowest,
    FastestAndSlowest,
    Representative,
}

#[derive(serde::Serialize)]
struct ThreadReport {
    name: String,
    start_time_ns: Option<NanoSecond>,
    range_ns: RangeI64,
    duration_ns: NanoSecond,
    duration_ms: f64,
    scope_count: usize,
    max_depth: usize,
    stream_bytes: usize,
}

#[derive(serde::Serialize)]
struct ScopeReport {
    scope_id: u32,
    function_name: String,
    scope_name: Option<String>,
    location: String,
    count: usize,
    bytes: usize,
    total_self_ns: NanoSecond,
    total_self_ms: f64,
    max_self_ns: NanoSecond,
    max_self_ms: f64,
    total_inclusive_ns: NanoSecond,
    total_inclusive_ms: f64,
}

#[derive(serde::Serialize)]
struct RangeI64 {
    start: i64,
    end: i64,
}

#[derive(serde::Serialize)]
struct RangeU64 {
    start: u64,
    end: u64,
}

impl ProfileReport {
    pub fn from_frame_view(frame_view: &FrameView) -> anyhow::Result<Self> {
        let recent_frames: Vec<_> = frame_view.recent_frames().cloned().collect();
        if recent_frames.is_empty() {
            anyhow::bail!("no profiling data to export");
        }

        let retained_frames: Vec<_> = frame_view.all_uniq().cloned().collect();
        let selected_frames = select_report_frames(&retained_frames);
        let selected_frames = selected_frames
            .into_iter()
            .map(|(role, frame)| frame_report(frame_view.scope_collection(), role, &frame))
            .collect::<anyhow::Result<_>>()?;

        Ok(Self {
            schema_version: SCHEMA_VERSION,
            summary: ReportSummary::new(frame_view, &recent_frames, &retained_frames),
            selected_frames,
        })
    }
}

impl ReportSummary {
    fn new(
        frame_view: &FrameView,
        recent_frames: &[Arc<FrameData>],
        retained_frames: &[Arc<FrameData>],
    ) -> Self {
        let mut durations: Vec<_> = recent_frames
            .iter()
            .map(|frame| frame.duration_ns())
            .collect();
        durations.sort_unstable();

        let avg = durations.iter().sum::<NanoSecond>() / durations.len() as NanoSecond;
        let fastest = durations[0];
        let slowest = *durations.last().unwrap_or(&fastest);
        let duration_ns = DurationSummary {
            avg,
            median: percentile(&durations, 0.5),
            p90: percentile(&durations, 0.9),
            p95: percentile(&durations, 0.95),
            p99: percentile(&durations, 0.99),
            p999: percentile(&durations, 0.999),
            fastest,
            slowest,
        };

        let first_frame = retained_frames.first();
        let last_frame = retained_frames.last();
        let frame_index_range = first_frame.zip(last_frame).map(|(first, last)| RangeU64 {
            start: first.frame_index(),
            end: last.frame_index(),
        });
        let time_range_ns = first_frame.zip(last_frame).map(|(first, last)| RangeI64 {
            start: first.range_ns().0,
            end: last.range_ns().1,
        });

        let stats = frame_view.stats_full();

        Self {
            recent_frame_count: recent_frames.len(),
            retained_frame_count: retained_frames.len(),
            frame_index_range,
            time_range_ns,
            duration_ms: duration_ns.as_ms(),
            duration_ns,
            fastest_frame: retained_frames
                .iter()
                .min_by_key(|frame| frame.duration_ns())
                .map(|frame| FrameSummary::from_frame(frame)),
            slowest_frame: retained_frames
                .iter()
                .max_by_key(|frame| frame.duration_ns())
                .map(|frame| FrameSummary::from_frame(frame)),
            memory: MemorySummary::from_stats(stats),
            registered_scope_count: frame_view.scope_collection().scopes_by_id().len(),
        }
    }
}

impl DurationSummary {
    fn as_ms(&self) -> DurationSummaryMs {
        DurationSummaryMs {
            avg: ns_to_ms(self.avg),
            median: ns_to_ms(self.median),
            p90: ns_to_ms(self.p90),
            p95: ns_to_ms(self.p95),
            p99: ns_to_ms(self.p99),
            p999: ns_to_ms(self.p999),
            fastest: ns_to_ms(self.fastest),
            slowest: ns_to_ms(self.slowest),
        }
    }
}

impl MemorySummary {
    fn from_stats(stats: FrameStats) -> Self {
        Self {
            retained_bytes: stats.bytes_of_ram_used(),
            unpacked_frame_count: stats.unpacked_frames(),
        }
    }
}

impl FrameSummary {
    fn from_frame(frame: &FrameData) -> Self {
        Self {
            frame_index: frame.frame_index(),
            duration_ns: frame.duration_ns(),
            duration_ms: ns_to_ms(frame.duration_ns()),
        }
    }
}

fn frame_report(
    scope_collection: &ScopeCollection,
    role: FrameRole,
    frame: &Arc<FrameData>,
) -> anyhow::Result<FrameReport> {
    let unpacked = frame
        .unpacked()
        .context("failed to unpack selected frame")?;
    let threads = thread_reports(&unpacked);
    let top_scopes_by_self_time = top_scopes(scope_collection, &unpacked)?;
    let range_ns = unpacked.range_ns();

    Ok(FrameReport {
        role,
        frame_index: unpacked.frame_index(),
        range_ns: RangeI64 {
            start: range_ns.0,
            end: range_ns.1,
        },
        duration_ns: unpacked.duration_ns(),
        duration_ms: ns_to_ms(unpacked.duration_ns()),
        thread_count: unpacked.thread_streams.len(),
        scope_count: unpacked.meta.num_scopes,
        byte_count: unpacked.meta.num_bytes,
        threads,
        top_scopes_by_self_time,
    })
}

fn thread_reports(frame: &UnpackedFrameData) -> Vec<ThreadReport> {
    frame
        .thread_streams
        .iter()
        .map(|(thread, stream)| {
            let range = stream.range_ns;
            ThreadReport {
                name: thread.name.clone(),
                start_time_ns: thread.start_time_ns,
                range_ns: RangeI64 {
                    start: range.0,
                    end: range.1,
                },
                duration_ns: range.1 - range.0,
                duration_ms: ns_to_ms(range.1 - range.0),
                scope_count: stream.num_scopes,
                max_depth: stream.depth,
                stream_bytes: stream.stream.len(),
            }
        })
        .collect()
}

fn top_scopes(
    scope_collection: &ScopeCollection,
    frame: &UnpackedFrameData,
) -> anyhow::Result<Vec<ScopeReport>> {
    let mut stats = BTreeMap::<ScopeId, ScopeStats>::new();
    for stream in frame.thread_streams.values() {
        collect_stream(&mut stats, &stream.stream)?;
    }

    let mut scopes: Vec<_> = stats.into_iter().collect();
    scopes.sort_by(|(left_id, left), (right_id, right)| {
        right
            .total_self_ns
            .cmp(&left.total_self_ns)
            .then_with(|| right.max_self_ns.cmp(&left.max_self_ns))
            .then_with(|| left_id.cmp(right_id))
    });

    Ok(scopes
        .into_iter()
        .take(TOP_SCOPE_COUNT)
        .map(|(scope_id, stats)| {
            let details = scope_collection.fetch_by_id(&scope_id);
            ScopeReport {
                scope_id: scope_id.0.get(),
                function_name: details
                    .map_or_else(String::new, |details| details.function_name.to_string()),
                scope_name: details
                    .and_then(|details| details.scope_name.as_ref())
                    .map(ToString::to_string),
                location: details.map_or_else(String::new, |details| details.location()),
                count: stats.count,
                bytes: stats.bytes,
                total_self_ns: stats.total_self_ns,
                total_self_ms: ns_to_ms(stats.total_self_ns),
                max_self_ns: stats.max_self_ns,
                max_self_ms: ns_to_ms(stats.max_self_ns),
                total_inclusive_ns: stats.total_inclusive_ns,
                total_inclusive_ms: ns_to_ms(stats.total_inclusive_ns),
            }
        })
        .collect())
}

#[derive(Default)]
struct ScopeStats {
    count: usize,
    bytes: usize,
    total_self_ns: NanoSecond,
    max_self_ns: NanoSecond,
    total_inclusive_ns: NanoSecond,
}

fn collect_stream(
    stats: &mut BTreeMap<ScopeId, ScopeStats>,
    stream: &Stream,
) -> anyhow::Result<()> {
    for scope in Reader::from_start(stream) {
        collect_scope(stats, stream, &scope.map_err(|err| anyhow!("{err:?}"))?)?;
    }
    Ok(())
}

fn collect_scope(
    stats: &mut BTreeMap<ScopeId, ScopeStats>,
    stream: &Stream,
    scope: &Scope<'_>,
) -> anyhow::Result<NanoSecond> {
    let mut ns_used_by_children = 0;
    for child_scope in
        Reader::with_offset(stream, scope.child_begin_position).map_err(|err| anyhow!("{err:?}"))?
    {
        let child_scope = child_scope.map_err(|err| anyhow!("{err:?}"))?;
        ns_used_by_children += collect_scope(stats, stream, &child_scope)?;
    }

    let self_time = scope.record.duration_ns.saturating_sub(ns_used_by_children);
    let scope_stats = stats.entry(scope.id).or_default();
    scope_stats.count += 1;
    scope_stats.bytes += scope_byte_size(scope);
    scope_stats.total_self_ns += self_time;
    scope_stats.max_self_ns = scope_stats.max_self_ns.max(self_time);
    scope_stats.total_inclusive_ns += scope.record.duration_ns;

    Ok(scope.record.duration_ns)
}

fn scope_byte_size(scope: &Scope<'_>) -> usize {
    1 + 4 + 8 + 1 + scope.record.data.len() + 8 + 1 + 8
}

fn select_report_frames(frames: &[Arc<FrameData>]) -> Vec<(FrameRole, Arc<FrameData>)> {
    let Some(fastest) = frames.iter().min_by_key(|frame| frame.duration_ns()) else {
        return vec![];
    };
    let Some(slowest) = frames.iter().max_by_key(|frame| frame.duration_ns()) else {
        return vec![];
    };

    if fastest.frame_index() == slowest.frame_index() {
        return vec![(FrameRole::FastestAndSlowest, fastest.clone())];
    }

    let min_index = fastest.frame_index().min(slowest.frame_index());
    let max_index = fastest.frame_index().max(slowest.frame_index());

    let mut selected = BTreeMap::<FrameIndex, (FrameRole, Arc<FrameData>)>::new();
    selected.insert(fastest.frame_index(), (FrameRole::Fastest, fastest.clone()));
    selected.insert(slowest.frame_index(), (FrameRole::Slowest, slowest.clone()));

    let in_between: Vec<_> = frames
        .iter()
        .filter(|frame| {
            let frame_index = frame.frame_index();
            min_index < frame_index && frame_index < max_index
        })
        .cloned()
        .collect();

    for frame in pick_evenly_spaced(&in_between, REPRESENTATIVE_FRAME_COUNT) {
        selected.insert(frame.frame_index(), (FrameRole::Representative, frame));
    }

    if selected.len() < REPRESENTATIVE_FRAME_COUNT + 2 {
        let remaining: Vec<_> = frames
            .iter()
            .filter(|frame| !selected.contains_key(&frame.frame_index()))
            .cloned()
            .collect();
        for frame in pick_evenly_spaced(&remaining, REPRESENTATIVE_FRAME_COUNT + 2 - selected.len())
        {
            selected.insert(frame.frame_index(), (FrameRole::Representative, frame));
        }
    }

    selected.into_values().collect()
}

fn pick_evenly_spaced(frames: &[Arc<FrameData>], count: usize) -> Vec<Arc<FrameData>> {
    if frames.is_empty() || count == 0 {
        return vec![];
    }
    if frames.len() <= count {
        return frames.to_vec();
    }

    (1..=count)
        .map(|slot| slot * (frames.len() + 1) / (count + 1))
        .map(|index| frames[index.saturating_sub(1)].clone())
        .collect()
}

fn percentile(sorted: &[NanoSecond], q: f64) -> NanoSecond {
    let n = sorted.len();
    let idx = ((n as f64 * q).floor() as usize).min(n - 1);
    sorted[idx]
}

fn ns_to_ms(ns: NanoSecond) -> f64 {
    ns as f64 * 1e-6
}

#[cfg(test)]
mod tests {
    use super::*;
    use puffin::{FrameData, StreamInfo, ThreadInfo};
    use std::collections::BTreeMap;

    fn frame(frame_index: FrameIndex, duration_ns: NanoSecond) -> Arc<FrameData> {
        FrameData::new(
            frame_index,
            BTreeMap::from([(
                ThreadInfo {
                    start_time_ns: None,
                    name: "test".to_owned(),
                },
                StreamInfo {
                    range_ns: (
                        frame_index as NanoSecond * 1_000,
                        frame_index as NanoSecond * 1_000 + duration_ns,
                    ),
                    ..Default::default()
                },
            )]),
            Vec::new(),
            true,
        )
        .unwrap()
        .into()
    }

    #[test]
    fn summary_uses_recent_frames_for_percentiles() {
        let mut frame_view = FrameView::default();
        for (frame_index, duration_ns) in [(0, 10), (1, 20), (2, 30), (3, 40), (4, 50), (5, 60)] {
            frame_view.add_frame(frame(frame_index, duration_ns));
        }

        let report = ProfileReport::from_frame_view(&frame_view).unwrap();

        assert_eq!(report.summary.recent_frame_count, 6);
        assert_eq!(report.summary.duration_ns.avg, 35);
        assert_eq!(report.summary.duration_ns.median, 40);
        assert_eq!(report.summary.duration_ns.p90, 60);
        assert_eq!(report.summary.duration_ns.fastest, 10);
        assert_eq!(report.summary.duration_ns.slowest, 60);
        assert_eq!(report.summary.fastest_frame.unwrap().frame_index, 0);
        assert_eq!(report.summary.slowest_frame.unwrap().frame_index, 5);
    }

    #[test]
    fn selects_fastest_slowest_and_representative_frames() {
        let frames: Vec<_> = [
            (0, 70),
            (1, 20),
            (2, 60),
            (3, 50),
            (4, 40),
            (5, 30),
            (6, 100),
            (7, 80),
        ]
        .into_iter()
        .map(|(frame_index, duration_ns)| frame(frame_index, duration_ns))
        .collect();

        let selected = select_report_frames(&frames);
        let selected_indices: Vec<_> = selected
            .iter()
            .map(|(_role, frame)| frame.frame_index())
            .collect();

        assert_eq!(selected_indices, vec![0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn serializes_report_from_existing_capture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../puffin/tests/data/capture_PFD4.puffin");
        let mut file = std::fs::File::open(path).unwrap();
        let frame_view = FrameView::read(&mut file).unwrap();
        let report = ProfileReport::from_frame_view(&frame_view).unwrap();
        let json = serde_json::to_string(&report).unwrap();

        assert!(json.contains("\"schema_version\":1"));
        assert!(!report.selected_frames.is_empty());
        assert!(
            report
                .selected_frames
                .iter()
                .any(|frame| !frame.top_scopes_by_self_time.is_empty())
        );
    }
}
