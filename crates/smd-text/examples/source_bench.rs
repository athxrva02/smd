//! Primitive source microbenchmark; see docs/performance.md for interpretation.
use smd_text::{
    SourceBuffer, Splice,
    map::PersistentMap,
    positions::{Gravity, SpanId, SpanIndex, TrackedSpan},
};
use smd_types::LineColumn;
use std::{collections::BTreeMap, hint::black_box, process::Command, sync::Arc, time::Instant};

struct Config {
    iterations: usize,
    warmup: usize,
    batch: usize,
    bytes: usize,
    pieces: usize,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut config = Self {
            iterations: 500,
            warmup: 25,
            batch: 16,
            bytes: 1024 * 1024,
            pieces: 1024,
        };
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            if flag == "--help" || flag == "-h" {
                return Err(
                    "usage: source_bench [--iterations N] [--warmup N] [--batch N] [--bytes N] [--pieces N]"
                        .into(),
                );
            }
            let value = args
                .next()
                .ok_or_else(|| format!("missing value for {flag}"))?
                .parse::<usize>()
                .map_err(|_| format!("invalid integer for {flag}"))?;
            match flag.as_str() {
                "--iterations" => config.iterations = value,
                "--warmup" => config.warmup = value,
                "--batch" => config.batch = value,
                "--bytes" => config.bytes = value,
                "--pieces" => config.pieces = value,
                _ => return Err(format!("unknown option: {flag}")),
            }
        }
        if !(1..=100_000).contains(&config.iterations)
            || config.warmup > 100_000
            || !(1..=100_000).contains(&config.batch)
            || !(64..=64 * 1024 * 1024).contains(&config.bytes)
            || !(2..=100_000).contains(&config.pieces)
        {
            return Err("limits: iterations 1..100000, warmup 0..100000, batch 1..100000, bytes 64..67108864, pieces 2..100000".into());
        }
        Ok(config)
    }
}

fn boundary_at_or_before(source: &str, mut offset: usize) -> usize {
    while !source.is_char_boundary(offset)
        || (offset > 0
            && source.as_bytes()[offset - 1] == b'\r'
            && source.as_bytes().get(offset) == Some(&b'\n'))
    {
        offset -= 1;
    }
    offset
}

fn measure(
    name: &str,
    config: &Config,
    document_bytes: usize,
    pieces: usize,
    mut operation: impl FnMut(),
) {
    for _ in 0..config.warmup {
        for _ in 0..config.batch {
            operation();
        }
    }
    let mut samples = Vec::with_capacity(config.iterations);
    for _ in 0..config.iterations {
        let started = Instant::now();
        for _ in 0..config.batch {
            operation();
        }
        samples.push(started.elapsed().as_nanos());
    }
    let total: u128 = samples.iter().sum();
    samples.sort_unstable();
    let percentile = |percent: usize| {
        samples[(samples.len() * percent).div_ceil(100) - 1] as f64 / config.batch as f64
    };
    let ops_per_second = config.iterations as f64 * config.batch as f64 * 1e9 / total.max(1) as f64;
    println!(
        "{name},{document_bytes},{pieces},{},{},{},{:.2},{:.2},{:.2},{ops_per_second:.2}",
        config.iterations,
        config.warmup,
        config.batch,
        percentile(50),
        percentile(95),
        percentile(99),
    );
}

fn index_cases(config: &Config) {
    // Synthetic ASCII-space positions, independent of the Markdown source
    // workload. The same --pieces knob controls the number of metadata entries.
    let mut index = SpanIndex::new();
    let mut flat_spans = Vec::new();
    let mut map = PersistentMap::new();
    let mut flat_map = BTreeMap::new();
    for key in 0..config.pieces {
        let span = TrackedSpan {
            id: SpanId(key as u64),
            range: key * 4 + 2..key * 4 + 3,
            start_gravity: Gravity::Right,
            end_gravity: Gravity::Left,
        };
        index = index.insert(span.clone()).unwrap();
        flat_spans.push(span);
        map = map.insert(key, key);
        flat_map.insert(key, key);
    }
    let size = config.pieces * 4 + 4;
    let middle = (config.pieces / 2) * 4;
    let query = middle + 2..middle + 3;
    for at in [0, middle] {
        let changed = index.apply_edit(at..at, 1).unwrap();
        assert!(changed.invalidated.is_empty());
        let mut expected = flat_spans.clone();
        for span in &mut expected {
            if span.range.start > at {
                span.range.start += 1;
                span.range.end += 1;
            }
        }
        assert_eq!(changed.index.spans(), expected);
    }
    let expected: Vec<_> = flat_spans
        .iter()
        .filter(|span| span.range.start < query.end && span.range.end > query.start)
        .cloned()
        .collect();
    assert_eq!(index.overlaps(query.clone()).unwrap(), expected);
    let key = config.pieces / 2;
    assert_eq!(map.get(&key), flat_map.get(&key));
    let changed_map = map.insert(key, usize::MAX);
    let mut changed_flat = flat_map.clone();
    changed_flat.insert(key, usize::MAX);
    assert!(changed_map.iter().eq(changed_flat.iter()));
    for (at, index_name, flat_name) in [
        (0, "index_snapshot_shift_all", "flat_snapshot_shift_all"),
        (
            middle,
            "index_snapshot_shift_suffix",
            "flat_snapshot_shift_suffix",
        ),
    ] {
        measure(index_name, config, size, config.pieces, || {
            black_box(index.apply_edit(black_box(at..at), black_box(1)).unwrap());
        });
        measure(flat_name, config, size, config.pieces, || {
            let mut changed = black_box(&flat_spans).clone();
            let at = black_box(at);
            for span in &mut changed {
                if span.range.start > at {
                    span.range.start += 1;
                    span.range.end += 1;
                }
            }
            black_box(changed);
        });
    }
    measure("index_overlap", config, size, config.pieces, || {
        black_box(index.overlaps(black_box(query.clone())).unwrap());
    });
    measure("flat_overlap_scan", config, size, config.pieces, || {
        let query = black_box(&query);
        black_box(
            black_box(&flat_spans)
                .iter()
                .filter(|span| span.range.start < query.end && span.range.end > query.start)
                .cloned()
                .collect::<Vec<_>>(),
        );
    });
    measure("map_snapshot_replace", config, 0, config.pieces, || {
        black_box(map.insert(black_box(key), black_box(usize::MAX)));
    });
    measure("btree_snapshot_replace", config, 0, config.pieces, || {
        let mut changed = black_box(&flat_map).clone();
        changed.insert(black_box(key), black_box(usize::MAX));
        black_box(changed);
    });
    let id = SpanId(key as u64);
    assert_eq!(index.get(id), Some(flat_spans[key].clone()));
    measure("index_get_by_id", config, size, config.pieces, || {
        black_box(index.get(black_box(id)));
    });
    measure("flat_get_by_id", config, size, config.pieces, || {
        let id = black_box(id);
        black_box(
            black_box(&flat_spans)
                .iter()
                .find(|span| span.id == id)
                .cloned(),
        );
    });
    measure("map_get", config, 0, config.pieces, || {
        black_box(map.get(black_box(&key)));
    });
    measure("btree_get", config, 0, config.pieces, || {
        black_box(flat_map.get(black_box(&key)));
    });
}

fn main() {
    let config = Config::parse().unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    let rustc = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_else(|| "unavailable".into());
    let revision = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_else(|| "unavailable".into());
    eprintln!(
        "smd-text primitive benchmark; os={}; arch={}; logical_cpus={}; debug_assertions={}; rustc={rustc}; git={revision}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(1, usize::from),
        cfg!(debug_assertions),
    );
    eprintln!(
        "Run a release build on an otherwise idle machine. Each timed sample batches operations; percentiles describe batch mean ns/op, not individual-operation tail latency. Samples include Instant overhead and result destruction. Git revision may have working-tree changes. No persistence, parsing, or concurrent authority is measured."
    );

    let line = "# Heading\r\nA café has exact source bytes.\n";
    let flat = line.repeat(config.bytes.div_ceil(line.len()));
    let allocation: Arc<str> = Arc::from(flat.as_str());
    let contiguous = SourceBuffer::new(allocation.clone());
    let at = boundary_at_or_before(&flat, flat.len() / 2);
    let edit = Splice {
        range: at..at,
        insert: "é".into(),
    };
    let mut expected = flat.clone();
    expected.insert_str(at, &edit.insert);
    assert_eq!(
        contiguous
            .apply(std::slice::from_ref(&edit))
            .unwrap()
            .to_source(),
        expected
    );

    // A fixed retained base makes every sample start with equivalent source and
    // fragmentation, instead of timing an ever-growing document/history.
    let mut fragmented = contiguous.clone();
    for _ in 0..config.pieces {
        fragmented = fragmented
            .apply(&[Splice {
                range: at..at,
                insert: "x".into(),
            }])
            .unwrap();
    }
    let mut fragmented_flat = flat.clone();
    fragmented_flat.insert_str(at, &"x".repeat(config.pieces));
    assert_eq!(fragmented.to_source(), fragmented_flat);
    let mut edited_fragmented = fragmented_flat.clone();
    edited_fragmented.insert_str(at, &edit.insert);
    assert_eq!(
        fragmented
            .apply(std::slice::from_ref(&edit))
            .unwrap()
            .to_source(),
        edited_fragmented
    );

    let read_start = boundary_at_or_before(&fragmented_flat, at.saturating_sub(128));
    let read_end = boundary_at_or_before(&fragmented_flat, (at + 256).min(fragmented_flat.len()));
    assert_eq!(
        fragmented.read(read_start..read_end).unwrap(),
        &fragmented_flat[read_start..read_end]
    );
    let position = boundary_at_or_before(&fragmented_flat, fragmented_flat.len().saturating_sub(7));
    assert_eq!(
        fragmented.line_column(position).unwrap(),
        LineColumn::at(&fragmented_flat, position).unwrap()
    );
    let pieces = fragmented.piece_count();
    let (_, source_work) =
        smd_text::diagnostics::measure(|| contiguous.apply(std::slice::from_ref(&edit)).unwrap());
    eprintln!("localized_source_edit_work={source_work:?}");
    let bytes = fragmented.len();
    eprintln!(
        "retained_contiguous={:?}",
        SourceBuffer::retained_stats(&[&contiguous])
    );
    eprintln!(
        "retained_fragmented={:?}",
        SourceBuffer::retained_stats(&[&fragmented])
    );
    eprintln!(
        "retained_snapshot_union={:?}",
        SourceBuffer::retained_stats(&[&contiguous, &fragmented])
    );

    println!(
        "case,document_bytes,items,iterations,warmup,batch,p50_mean_ns,p95_mean_ns,p99_mean_ns,ops_per_second"
    );
    measure(
        "tree_construct_shared_input",
        &config,
        flat.len(),
        contiguous.piece_count(),
        || {
            black_box(SourceBuffer::new(black_box(allocation.clone())));
        },
    );
    measure("flat_construct_clone", &config, flat.len(), 1, || {
        black_box(black_box(&flat).clone());
    });
    measure(
        "tree_snapshot_splice_contiguous",
        &config,
        flat.len(),
        contiguous.piece_count(),
        || {
            black_box(
                contiguous
                    .apply(black_box(std::slice::from_ref(&edit)))
                    .unwrap(),
            );
        },
    );
    measure(
        "flat_snapshot_splice_contiguous",
        &config,
        flat.len(),
        1,
        || {
            let mut changed = black_box(&flat).clone();
            changed.insert_str(black_box(at), black_box(&edit.insert));
            black_box(changed);
        },
    );
    measure(
        "tree_snapshot_splice_fragmented",
        &config,
        bytes,
        pieces,
        || {
            black_box(
                fragmented
                    .apply(black_box(std::slice::from_ref(&edit)))
                    .unwrap(),
            );
        },
    );
    measure("flat_snapshot_splice_fragmented", &config, bytes, 1, || {
        let mut changed = black_box(&fragmented_flat).clone();
        changed.insert_str(black_box(at), black_box(&edit.insert));
        black_box(changed);
    });
    measure("tree_read_borrowed", &config, bytes, pieces, || {
        black_box(fragmented.read(black_box(0..1)).unwrap());
    });
    measure("tree_read_cross_piece", &config, bytes, pieces, || {
        black_box(fragmented.read(black_box(read_start..read_end)).unwrap());
    });
    measure("flat_read_selected_borrow", &config, bytes, 1, || {
        black_box(&black_box(&fragmented_flat)[black_box(read_start..read_end)]);
    });
    measure("flat_read_selected_copy", &config, bytes, 1, || {
        black_box(black_box(&fragmented_flat)[black_box(read_start..read_end)].to_owned());
    });
    measure("tree_line_column", &config, bytes, pieces, || {
        black_box(fragmented.line_column(black_box(position)).unwrap());
    });
    measure("flat_line_column_scan", &config, bytes, 1, || {
        black_box(LineColumn::at(black_box(&fragmented_flat), black_box(position)).unwrap());
    });
    index_cases(&config);
}
