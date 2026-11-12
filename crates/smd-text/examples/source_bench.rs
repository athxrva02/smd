//! Primitive source microbenchmark; see docs/performance.md for interpretation.
use smd_text::{SourceBuffer, Splice};
use smd_types::LineColumn;
use std::{hint::black_box, process::Command, sync::Arc, time::Instant};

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
        "case,document_bytes,pieces,iterations,warmup,batch,p50_mean_ns,p95_mean_ns,p99_mean_ns,ops_per_second"
    );
    measure(
        "tree_construct_shared_input",
        &config,
        flat.len(),
        1,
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
        1,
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
}
