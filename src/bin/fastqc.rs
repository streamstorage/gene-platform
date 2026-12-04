use clap::Parser;
use gene_platform::analytics::config::Config;
use gene_platform::analytics::qc::config::{load_adapters, load_contaminants, load_limits};
use gene_platform::analytics::qc::{modules, report};
use gene_platform::analytics::runner;
use gene_platform::analytics::sequence::{Process, erase_process, strip_extensions};
use gene_platform::utils::available_parallelism;
use std::path::{Path, PathBuf};
use std::time::Instant;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

/// fastqc - A high throughput sequence QC analysis tool
#[derive(Parser, Debug)]
#[command(name = "fastqc", version, about)]
struct Cli {
    /// Create report files in the specified output directory.
    /// The directory must already exist.
    #[arg(short, long, value_name = "DIR")]
    outdir: Option<PathBuf>,

    /// Total thread budget for the run [default: available CPUs ].
    #[arg(short, long, value_name = "N", value_parser = parse_threads)]
    threads: Option<usize>,

    /// Background gzip decoders for .fastq.gz file. If no the index file specified,
    /// it will be 1 by default, 0 decodes on the reading thread.
    /// If index file is specified, setting this value would make only one file reader.
    #[arg(long = "decompress-threads", value_name = "N")]
    decompress_threads: Option<usize>,

    /// Specifies processers and file readers ratio
    #[arg(short, long, value_name = "BOOL", default_value = "false")]
    parallel_process: bool,

    /// Specifies processers and file readers ratio
    #[arg(short, long, value_name = "N", default_value = "1.0")]
    ratio: f64,

    /// Specifies the truncation length used for duplicate detection.
    /// Reads longer than this value will be truncated before checking for duplicates.
    // Java uses --dup_length (underscore)
    #[arg(
        long = "dup_length",
        alias = "dup-length",
        value_name = "N",
        default_value = "0"
    )]
    dup_length: usize,

    /// Specifies a non-default file which contains the list of contaminants to
    /// screen overrepresented sequences against.
    #[arg(short = 'c', long, value_name = "FILE")]
    contaminants: Option<PathBuf>,

    /// Specifies a non-default file which contains the list of adapter sequences
    /// which will be explicitly searched against the library.
    #[arg(short, long, value_name = "FILE")]
    adapters: Option<PathBuf>,

    /// Specifies a non-default file which contains a set of criteria used to
    /// determine the warn/error limits for the various modules.
    #[arg(short, long, value_name = "FILE")]
    limits: Option<PathBuf>,

    /// Specify the gzip index file. By default, it would be set to .fastq.rgzidx if it exists.
    #[arg(short, long, value_name = "FILE")]
    index_file: Option<PathBuf>,

    /// Input file (one fastq, or fastq.gz file).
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

fn main() {
    env_logger::init_from_env(env_logger::Env::new().default_filter_or("info"));

    let mut cli = Cli::parse();

    let total_threads = cli.threads.unwrap_or_else(available_parallelism).max(1);

    if let Some(ref threads) = cli.decompress_threads
        && total_threads <= *threads
    {
        log::error!("Threads should be above decompress_threads.");
        return;
    }

    if cli.ratio <= 0. {
        log::error!("Radio should be above 0.");
        return;
    }

    // Validate output directory exists if specified
    if let Some(ref dir) = cli.outdir
        && !dir.is_dir()
    {
        log::error!(
            "Output directory '{}' does not exist or is not a directory",
            dir.display()
        );
        return;
    }

    if cli.index_file.is_none() {
        let name = cli.file.file_stem().expect("file stem");
        let folder = cli.file.parent().expect("parent folder");
        let mut index_file_name = std::ffi::OsString::new();
        index_file_name.push(name);
        index_file_name.push(".rgzidx");
        let index_file = folder.join(index_file_name);
        let path = Path::new(&index_file);
        if path.is_file() {
            log::info!("Found gzip index file: {}", path.to_string_lossy());
            cli.index_file = Some(index_file);
        }
    }

    let config = Config {
        threads: total_threads,
        decompress_threads: cli.decompress_threads,
        parallel_process: cli.parallel_process,
        ratio: cli.ratio,
        index_file: cli.index_file,
    };

    let adapters = load_adapters(cli.adapters).expect("adapters");
    let contaminants = load_contaminants(cli.contaminants).expect("contaminants");

    let file_name = cli
        .file
        .file_name()
        .expect("file name")
        .to_string_lossy()
        .into_owned();
    let output_dir = cli
        .outdir
        .clone()
        .unwrap_or_else(|| cli.file.parent().expect("parent folder").to_path_buf());
    let base_name = strip_extensions(&file_name);

    let start = Instant::now();

    let processers = vec![
        erase_process(Box::new(modules::basic_stats::BasicStatistics::new(
            file_name.clone(),
        ))
            as Box<dyn Process<Value = modules::basic_stats::StatisticsCounters>>),
        erase_process(
            Box::new(modules::per_base_quality::PerBaseSequenceQuality::default())
                as Box<dyn Process<Value = modules::per_base_quality::PerBaseQualityCounts>>,
        ),
        erase_process(
            Box::new(modules::per_tile_quality::PerTileSequenceQuality::default())
                as Box<dyn Process<Value = modules::per_tile_quality::PerTileQualityScores>>,
        ),
        erase_process(
            Box::new(modules::per_sequence_quality::PerSequenceQualityScores::default())
                as Box<dyn Process<Value = modules::per_sequence_quality::QualityScores>>,
        ),
        erase_process(
            Box::new(modules::per_base_content::PerBaseSequenceContent::default())
                as Box<dyn Process<Value = modules::per_base_content::SequenceContent>>,
        ),
        erase_process(
            Box::new(modules::gc_content::PerSequenceGCContent::default())
                as Box<dyn Process<Value = modules::gc_content::GCContent>>,
        ),
        erase_process(Box::new(modules::n_content::PerBaseNContent::default())
            as Box<dyn Process<Value = modules::n_content::NContent>>),
        erase_process(
            Box::new(modules::length_distribution::SequenceLengthDistribution::default())
                as Box<dyn Process<Value = modules::length_distribution::LengthDistribution>>,
        ),
        erase_process(Box::new(
            modules::overrepresented_seqs::OverrepresentedSequences::new(
                cli.dup_length,
                &contaminants,
            ),
        )
            as Box<
                dyn Process<Value = modules::overrepresented_seqs::OverRepresentedData>,
            >),
        erase_process(
            Box::new(modules::adapter_content::AdapterContent::new(&adapters))
                as Box<dyn Process<Value = modules::adapter_content::AdapterContentData>>,
        ),
    ];

    let mut values = runner::run(&config, cli.file, processers).expect("runner");
    let basic_statistics = values
        .remove(0)
        .into_any()
        .downcast::<modules::basic_stats::StatisticsCounters>()
        .expect("cast StatisticsCounters");
    let per_base_sequence_quality = values
        .remove(0)
        .into_any()
        .downcast::<modules::per_base_quality::PerBaseQualityCounts>()
        .expect("cast PerBaseQualityCounts");
    let per_tile_sequence_quality = values
        .remove(0)
        .into_any()
        .downcast::<modules::per_tile_quality::PerTileQualityScores>()
        .expect("cast PerTileQualityScores");
    let per_sequence_quality_scores = values
        .remove(0)
        .into_any()
        .downcast::<modules::per_sequence_quality::QualityScores>()
        .expect("cast QualityScores");
    let per_base_sequence_count = values
        .remove(0)
        .into_any()
        .downcast::<modules::per_base_content::SequenceContent>()
        .expect("cast SequenceContent");
    let per_sequence_gc_content = values
        .remove(0)
        .into_any()
        .downcast::<modules::gc_content::GCContent>()
        .expect("cast GCContent");
    let per_base_n_content = values
        .remove(0)
        .into_any()
        .downcast::<modules::n_content::NContent>()
        .expect("cast NContent");
    let sequence_length_distribution = values
        .remove(0)
        .into_any()
        .downcast::<modules::length_distribution::LengthDistribution>()
        .expect("cast LengthDistribution");
    let over_represented_sequences = values
        .remove(0)
        .into_any()
        .downcast::<modules::overrepresented_seqs::OverRepresentedData>()
        .expect("cast OverRepresentedData");
    let adapter_content = values
        .remove(0)
        .into_any()
        .downcast::<modules::adapter_content::AdapterContentData>()
        .expect("cast AdapterContentData");

    let sequence_duplication_levels =
        modules::duplication_level::DuplicationLevel::from(*over_represented_sequences.clone());
    let sequence_duplication_levels = Box::new(sequence_duplication_levels);

    let limits = load_limits(cli.limits).expect("limits");
    let mut modules = [
        basic_statistics as Box<dyn modules::QCModule>,
        per_base_sequence_quality as Box<dyn modules::QCModule>,
        per_tile_sequence_quality as Box<dyn modules::QCModule>,
        per_sequence_quality_scores as Box<dyn modules::QCModule>,
        per_base_sequence_count as Box<dyn modules::QCModule>,
        per_sequence_gc_content as Box<dyn modules::QCModule>,
        per_base_n_content as Box<dyn modules::QCModule>,
        sequence_length_distribution as Box<dyn modules::QCModule>,
        sequence_duplication_levels as Box<dyn modules::QCModule>,
        over_represented_sequences as Box<dyn modules::QCModule>,
        adapter_content as Box<dyn modules::QCModule>,
    ];
    for module in modules.iter_mut() {
        module.calc(&limits).expect("calc");
    }

    let duration = start.elapsed();
    let total_secs = duration.as_secs();
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;
    println!("elapsed time: {:02}:{:02}", minutes, seconds);

    let html_path = output_dir.join(format!("{}_pgx_fastqc.html", base_name));
    let html_content =
        report::html::generate_html_report(&modules, &file_name).expect("generate html content");
    std::fs::write(&html_path, &html_content).expect("write html report");

    let zip_path = output_dir.join(format!("{}_pgx_fastqc.zip", base_name));
    let file = std::fs::File::create(zip_path).expect("zip file");
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let folder = format!("{}_fastqc", base_name);
    zip.add_directory(format!("{}/", folder), options)
        .expect("add zip directory");

    // summary.txt
    // summary.txt is written during startDocument(), before module content
    zip.start_file(format!("{}/summary.txt", folder), options)
        .expect("start summary file");
    report::text::write_summary(&modules, &file_name, &mut zip).expect("write summary file");

    // fastqc_data.txt
    zip.start_file(format!("{}/fastqc_data.txt", folder), options)
        .expect("start fastqc_data file");
    report::text::write_fastqc_data(&modules, &mut zip).expect("write fastqc_data file");

    zip.finish().expect("finish zip");
}
