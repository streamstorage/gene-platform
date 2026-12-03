use clap::Parser;
use gene_platform::utils::available_parallelism;
use rapidgzip_core::{Decoder, IndexOptions};
use std::fs::File;
use std::io::{self, Error, ErrorKind};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::Instant;

/// fastq-index - A high throughput index builder for gziped fastq file.
#[derive(Parser, Debug)]
#[command(name = "fastq-index", version, about)]
struct Cli {
    /// Total thread budget for the run [default: available CPUs].
    #[arg(short, long, value_name = "N", value_parser = parse_threads)]
    threads: Option<usize>,

    /// Specify the output rapidgzip-core index file. By default, it would be put alongside of fastq.gz file, with name of fastq.rgzidx.
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// Input file (one fastq.gz file).
    #[arg(required = true)]
    file: PathBuf,
}

fn parse_threads(value: &str) -> Result<usize, String> {
    match value.parse::<usize>() {
        Ok(0) => Err("must be at least 1".to_string()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();

    let total_threads = cli.threads.unwrap_or_else(available_parallelism).max(1);

    let decoder = Decoder::builder()
        .decoder_threads(total_threads)
        .count_lines(true)
        .build()
        .expect("decoder");
    let source = File::open(&cli.file)?;
    let name = cli
        .file
        .file_stem()
        .ok_or_else(|| Error::new(ErrorKind::InvalidFilename, "Invalid input file"))?;
    let index_file_path = if let Some(path) = cli.output {
        path
    } else {
        let folder = cli
            .file
            .parent()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Invalid input file folder"))?;
        let mut index_file_name = std::ffi::OsString::new();
        index_file_name.push(name);
        index_file_name.push(".rgzidx");
        folder.join(index_file_name)
    };
    let mut index_file = File::create(index_file_path)?;

    let start = Instant::now();

    let opts = IndexOptions {
        checkpoint_spacing: NonZeroU64::new(64 * 1024 * 1024).unwrap(),
        ..IndexOptions::default()
    };
    let report = decoder
        .decode_with_index(&source, &mut std::io::sink(), opts)
        .map_err(|e| Error::new(ErrorKind::Interrupted, e))?;

    report
        .index
        .write_native(&mut index_file)
        .map_err(Error::other)?;
    println!(
        "total lines: {}",
        report.index.total_line_count().unwrap_or(0),
    );

    let duration = start.elapsed();
    let total_secs = duration.as_secs();
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;
    println!("elapsed time: {:02}:{:02}", minutes, seconds);

    Ok(())
}
