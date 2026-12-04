use super::config::Config;
use super::sequence::fastq::FastqFile;
use super::sequence::{ErasedProcess, ProcessedValue, Sequence, SequenceFile};

use rayon::ThreadPoolBuilder;
use rayon::prelude::*;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;

/// Bounded capacity of each processor's batch queue. Provides backpressure so the
/// reader can run at most this many batches ahead of the slowest processor,
/// keeping peak memory bounded. Matches the Java pipeline's queue capacity.
const QUEUE_CAPACITY: usize = 32;

/// Number of sequences the reader batches before publishing to the processors.
/// Matches the Java pipeline's batch size. Large enough to amortise channel and
/// Arc overhead, small enough to keep the processors fed and memory bounded.
const BATCH_SIZE: usize = 1024;

/// Byte ceiling on a single batch, applied alongside [`BATCH_SIZE`].
///
/// A record count alone does not bound memory: at [`QUEUE_CAPACITY`] batches of
/// [`BATCH_SIZE`] records the pipeline holds ~32k records however big they are,
/// which is a few MB of Illumina reads but gigabytes of long reads, per file
/// analysed concurrently.
///
/// Capping the bytes too holds the pipeline to roughly
/// `QUEUE_CAPACITY * BATCH_BYTES` per file whatever the read length. Short
/// reads never reach the cap (1024 x ~250 B is well under it).
const BATCH_BYTES: usize = 1024 * 1024;

fn open_sequence_file(
    config: &Config,
    path: impl AsRef<Path>,
) -> io::Result<Vec<Box<dyn SequenceFile>>> {
    let files = FastqFile::open(config, path)?;
    Ok(files
        .into_iter()
        .map(|f| Box::new(f) as Box<dyn SequenceFile>)
        .collect())
}

pub fn run(
    config: &Config,
    path: impl AsRef<Path>,
    processers: Vec<Box<dyn ErasedProcess>>,
) -> io::Result<Vec<Box<dyn ProcessedValue>>> {
    let mut seq_files = open_sequence_file(config, path)?;
    if seq_files.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no sequence files",
        ));
    }

    // Feed every sequence through all modules. With a budget of one thread we
    // take the original single-threaded path (byte-identical, no pipeline
    // overhead); otherwise a reader thread batches records and hands them to
    // worker threads that each own a disjoint subset of the modules. Either way
    // each module sees every sequence exactly once, in file order, on a single
    // thread, so the accumulated state -- and the resulting report -- is
    // identical regardless of the thread budget.
    //
    // There is no point in more workers than there are modules, so cap the
    // worker count by the number of active modules.
    let background_threads = seq_files.iter().map(|f| f.background_threads()).sum();
    let num_processors = config.threads.saturating_sub(background_threads);

    log::info!("Sequence file readers: {}", seq_files.len());
    log::info!("Number of gzip background threads: {}", background_threads);

    if num_processors == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no thread to process",
        ));
    }

    // Supported mode:
    // 1. sequencial read + process the whole file from begining to end
    // 2. divide file into multi sections, for each section, sequencial read + process on the same thread.
    // 3. divide file into multi sections, each section owns a dedicated channel, reader and processer. reader:processer = 1:1.
    // 4. divide file into multi sections, each section owns on reader but shares one mpmc channel, multiple processer on different threads. reader:processer = M:N.
    // TODO:
    // 1. divide file into multi sections, each section owns on reader but shares one mpsc channel and process on one thread. reader:processer = M:1.
    let v = if seq_files.len() == 1 && num_processors == 1 {
        log::info!("Process the sequence file in one thread");
        process_sequences_sequential(seq_files[0].as_mut(), processers)?
    } else {
        process_sequences_parallel(
            &mut seq_files,
            num_processors,
            config.parallel_process,
            processers,
        )?
    };
    Ok(v)
}

fn process_sequences_sequential(
    seq_file: &mut dyn SequenceFile,
    mut processers: Vec<Box<dyn ErasedProcess>>,
) -> io::Result<Vec<Box<dyn ProcessedValue>>> {
    loop {
        match seq_file.next() {
            Some(Ok(seq)) => {
                processers.iter_mut().for_each(|p| p.process(&seq));
            }
            Some(Err(e)) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, e));
            }
            None => break, // EOF
        }
    }
    Ok(processers.iter().map(|p| p.ref_into()).collect())
}

fn process_sequences_parallel(
    seq_files: &mut Vec<Box<dyn SequenceFile>>,
    num_processors: usize,
    parallel_process: bool,
    processers: Vec<Box<dyn ErasedProcess>>,
) -> io::Result<Vec<Box<dyn ProcessedValue>>> {
    if seq_files.len() == 1 && !parallel_process {
        let num_workers = (num_processors - 1).min(processers.len());
        log::info!(
            "Process the whole sequence file by deviding processers into groups: {}",
            num_workers
        );

        let groups = partition_processers_by_cost(processers, num_workers);

        // One bounded queue per worker. The reader publishes the same Arc-shared
        // batch to every queue; workers only read from the sequences, never mutate
        // them, so sharing is safe. Bounded capacity gives backpressure so the
        // reader runs at most QUEUE_CAPACITY batches ahead of the slowest worker.
        let (senders, receivers): (Vec<_>, Vec<_>) = (0..num_workers)
            .map(|_| sync_channel::<Arc<Vec<Sequence>>>(QUEUE_CAPACITY))
            .unzip();

        let mut reader_error: Option<io::Error> = None;

        // thread::scope lets the workers borrow from this stack frame and guarantees
        // they are all joined before the scope returns.
        let processed: Vec<Vec<(usize, Box<dyn ErasedProcess>)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = groups
                .into_iter()
                .zip(receivers)
                .map(|(mut group, rx)| {
                    scope.spawn(move || {
                        // Drain batches until the reader drops its senders (EOF) or
                        // an error closes the channel.
                        while let Ok(batch) = rx.recv() {
                            for seq in batch.iter() {
                                for (_, processer) in group.iter_mut() {
                                    processer.process(seq);
                                }
                            }
                        }
                        group
                    })
                })
                .collect();

            // Reader loop runs on the calling thread: pull records, fill a batch,
            // and publish it to every worker queue. A batch is published once it is
            // full by either measure -- record count or bytes; see [`BATCH_BYTES`]
            // for why a count alone is not enough.
            let mut batch: Vec<Sequence> = Vec::with_capacity(BATCH_SIZE);
            let mut batch_bytes = 0usize;
            'read: loop {
                match seq_files[0].next() {
                    Some(Ok(seq)) => {
                        batch_bytes += seq.heap_bytes();
                        batch.push(seq);
                        if batch.len() == BATCH_SIZE || batch_bytes >= BATCH_BYTES {
                            let full =
                                std::mem::replace(&mut batch, Vec::with_capacity(BATCH_SIZE));
                            batch_bytes = 0;
                            let shared = Arc::new(full);
                            for tx in &senders {
                                // A send error means a worker panicked and dropped
                                // its receiver; stop reading so we don't deadlock on
                                // a full queue, and surface the panic via join below.
                                if tx.send(Arc::clone(&shared)).is_err() {
                                    break 'read;
                                }
                            }
                        }
                    }
                    Some(Err(e)) => {
                        reader_error = Some(io::Error::new(io::ErrorKind::InvalidData, e));
                        break;
                    }
                    None => break, // EOF
                }
            }

            // Publish the final partial batch (unless a read error aborted the run).
            if reader_error.is_none() && !batch.is_empty() {
                let shared = Arc::new(batch);
                for tx in &senders {
                    let _ = tx.send(Arc::clone(&shared));
                }
            }

            // Dropping the senders signals EOF; workers exit their recv loop and
            // return their (now fully-processed) module group.
            drop(senders);

            handles
                .into_iter()
                .map(|h| h.join().expect("analysis worker thread panicked"))
                .collect()
        });

        if let Some(e) = reader_error {
            return Err(e);
        }

        // Reassemble the modules in their original report order.
        let mut rebuilt: Vec<(usize, Box<dyn ErasedProcess>)> =
            processed.into_iter().flatten().collect();
        rebuilt.sort_by_key(|(idx, _)| *idx);
        return Ok(rebuilt
            .into_iter()
            .map(|(_, processer)| processer.ref_into())
            .collect());
    }

    let pool = ThreadPoolBuilder::new()
        .num_threads(seq_files.len())
        .build()
        .map_err(|e| io::Error::other(format!("Failed to create thread pool: {}", e)))?;

    // // For read speed boundary detection only.
    // // OED00091183_L99A_1.fq.gz 6.7G / OED00091183_L99A_1.fq.gzi 22M
    // // 10 sections: 23s
    // // 20 sections: 15s
    // // 30 sections: 12s
    // // 40 sections: 12s
    // let v = pool.install(|| {
    //     seq_files
    //         .par_iter_mut()
    //         .map(|seq_file| {
    //             while let Some(_seq) = seq_file.next() {
    //             }
    //             let p = processers.clone();
    //             Ok(p
    //                 .iter()
    //                 .map(|p| p.ref_into())
    //                 .collect::<Vec<Box<dyn ProcessedValue>>>())
    //         })
    //         .try_reduce_with(|left, right| {
    //             left.into_iter().zip(right).map(|(a, b)| a.add(b)).collect()
    //         })
    //         .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::InvalidData, "empty")))
    // })?;

    let v = if parallel_process {
        let processer_threads = num_processors - seq_files.len();
        log::info!("Processer threads: {}", processer_threads);

        if processer_threads == seq_files.len() {
            pool.install(|| {
                seq_files
                    .par_iter_mut()
                    .map(|seq_file| {
                        let (tx, rx) = sync_channel::<Arc<Vec<Sequence>>>(QUEUE_CAPACITY);

                        let mut processers = processers.clone();
                        let mut processer_refs: Vec<&mut Box<dyn ErasedProcess>> =
                            processers.iter_mut().collect();

                        std::thread::scope(move |scope| {
                            scope.spawn(move || {
                                while let Ok(seqs) = rx.recv() {
                                    for seq in seqs.iter() {
                                        for processer in processer_refs.iter_mut() {
                                            (*processer).process(seq);
                                        }
                                    }
                                }
                            });

                            // Reader loop runs on the calling thread: pull records, fill a batch,
                            // and publish it to every worker queue. A batch is published once it is
                            // full by either measure -- record count or bytes; see [`BATCH_BYTES`]
                            // for why a count alone is not enough.
                            let mut batch: Vec<Sequence> = Vec::with_capacity(BATCH_SIZE);
                            let mut batch_bytes = 0usize;
                            let mut reader_error: Option<io::Error> = None;
                            loop {
                                match seq_file.next() {
                                    Some(Ok(seq)) => {
                                        batch_bytes += seq.heap_bytes();
                                        batch.push(seq);
                                        if batch.len() == BATCH_SIZE || batch_bytes >= BATCH_BYTES {
                                            let shared = std::mem::replace(
                                                &mut batch,
                                                Vec::with_capacity(BATCH_SIZE),
                                            );
                                            let shared = Arc::new(shared);
                                            batch_bytes = 0;
                                            // A send error means a worker panicked and dropped
                                            // its receiver; stop reading so we don't deadlock on
                                            // a full queue, and surface the panic via join below.
                                            if tx.send(Arc::clone(&shared)).is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    Some(Err(e)) => {
                                        reader_error =
                                            Some(io::Error::new(io::ErrorKind::InvalidData, e));
                                        break;
                                    }
                                    None => break, // EOF
                                }
                            }

                            // Publish the final partial batch (unless a read error aborted the run).
                            if reader_error.is_none() && !batch.is_empty() {
                                let shared = Arc::new(batch);
                                let _ = tx.send(Arc::clone(&shared));
                            }

                            // Dropping the senders signals EOF; workers exit their recv loop and
                            // return their (now fully-processed) module group.
                            drop(tx);
                        });

                        Ok(processers
                            .iter()
                            .map(|p| p.ref_into())
                            .collect::<Vec<Box<dyn ProcessedValue>>>())
                    })
                    .try_reduce_with(|left, right| {
                        left.into_iter().zip(right).map(|(a, b)| a.add(b)).collect()
                    })
                    .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::InvalidData, "empty")))
            })?
        } else {
            let processer_pool = ThreadPoolBuilder::new()
                .num_threads(processer_threads)
                .build()
                .map_err(|e| {
                    io::Error::other(format!("Failed to create read thread pool: {}", e))
                })?;
            let threads: Vec<usize> = (1..=processer_threads).collect();

            let (tx, rx) = crossbeam_channel::bounded::<Arc<Vec<Sequence>>>(QUEUE_CAPACITY);

            pool.scope(|scope| {
                for seq_file in seq_files {
                    let tx = tx.clone();
                    scope.spawn(move |_| {
                        // Reader loop runs on the calling thread: pull records, fill a batch,
                        // and publish it to every worker queue. A batch is published once it is
                        // full by either measure -- record count or bytes; see [`BATCH_BYTES`]
                        // for why a count alone is not enough.
                        let mut batch: Vec<Sequence> = Vec::with_capacity(BATCH_SIZE);
                        let mut batch_bytes = 0usize;
                        let mut reader_error: Option<io::Error> = None;
                        loop {
                            match seq_file.next() {
                                Some(Ok(seq)) => {
                                    batch_bytes += seq.heap_bytes();
                                    batch.push(seq);
                                    if batch.len() == BATCH_SIZE || batch_bytes >= BATCH_BYTES {
                                        let shared = std::mem::replace(
                                            &mut batch,
                                            Vec::with_capacity(BATCH_SIZE),
                                        );
                                        let shared = Arc::new(shared);
                                        batch_bytes = 0;
                                        // A send error means a worker panicked and dropped
                                        // its receiver; stop reading so we don't deadlock on
                                        // a full queue, and surface the panic via join below.
                                        if tx.send(Arc::clone(&shared)).is_err() {
                                            break;
                                        }
                                    }
                                }
                                Some(Err(e)) => {
                                    reader_error =
                                        Some(io::Error::new(io::ErrorKind::InvalidData, e));
                                    break;
                                }
                                None => break, // EOF
                            }
                        }

                        // Publish the final partial batch (unless a read error aborted the run).
                        if reader_error.is_none() && !batch.is_empty() {
                            let shared = Arc::new(batch);
                            let _ = tx.send(Arc::clone(&shared));
                        }

                        // Dropping the senders signals EOF; workers exit their recv loop and
                        // return their (now fully-processed) module group.
                        drop(tx);
                    });
                }
                drop(tx);

                processer_pool.install(|| {
                    threads
                        .par_iter()
                        .map(|_| {
                            let mut processers = processers.clone();
                            let mut processer_refs: Vec<&mut Box<dyn ErasedProcess>> =
                                processers.iter_mut().collect();
                            let rx = rx.clone();

                            while let Ok(seqs) = rx.recv() {
                                for seq in seqs.iter() {
                                    for processer in processer_refs.iter_mut() {
                                        (*processer).process(seq);
                                    }
                                }
                            }

                            Ok(processers
                                .iter()
                                .map(|p| p.ref_into())
                                .collect::<Vec<Box<dyn ProcessedValue>>>())
                        })
                        .try_reduce_with(|left, right| {
                            left.into_iter().zip(right).map(|(a, b)| a.add(b)).collect()
                        })
                        .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::InvalidData, "empty")))
                })
            })?
        }
    } else {
        log::info!("Process each sequence file section in one thread");
        pool.install(|| {
            seq_files
                .par_iter_mut()
                .map(|seq_file| {
                    let p = processers.clone();
                    process_sequences_sequential(seq_file.as_mut(), p)
                })
                .try_reduce_with(|left, right| {
                    left.into_iter().zip(right).map(|(a, b)| a.add(b)).collect()
                })
                .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::InvalidData, "empty")))
        })?
    };

    Ok(v)
}

/// Partition the modules across `num_workers` groups to balance their estimated
/// cost, using the classic longest-processing-time (LPT) greedy: take modules
/// heaviest-first (by [`QCModule::cost_hint`]) and drop each onto the currently
/// lightest group. This keeps the few expensive modules (per-base quality and
/// content, adapter, ...) on separate workers rather than piling two onto one,
/// which is what bounds the makespan of the pipeline. Each module is tagged
/// with its original index so report order can be restored afterwards; the
/// assignment never changes results, only how evenly the work is spread. Pure
/// and deterministic (ties break to the lowest group index).
///
/// This is free to place any module on any worker *because every module's
/// per-sequence processing is independent* — a module accumulates only into
/// its own state as it sees the stream in file order. The one pair that shares
/// state, DuplicationLevel and OverRepresentedSeqs (via an `Arc<Mutex<_>>`), is
/// safe because only OverRepresentedSeqs writes per sequence; DuplicationLevel
/// reads that shared data once at finalize, after all workers have joined. If a
/// future change makes two modules write shared state per sequence, they can no
/// longer be split blindly and must be co-located on one worker instead (see
/// the note on `DuplicationLevel::process_sequence`).
fn partition_processers_by_cost(
    processers: Vec<Box<dyn ErasedProcess>>,
    num_workers: usize,
) -> Vec<Vec<(usize, Box<dyn ErasedProcess>)>> {
    // A hard assert, not a debug one: every index below assumes a group exists,
    // so a zero here is an out-of-bounds panic in release rather than a
    // diagnosable one. The sequential path handles the no-worker case.
    assert!(num_workers > 0, "partition needs at least one worker");

    let mut order: Vec<(usize, Box<dyn ErasedProcess>)> =
        processers.into_iter().enumerate().collect();
    order.sort_by_key(|entry| std::cmp::Reverse(entry.1.cost_hint()));

    let mut groups: Vec<Vec<(usize, Box<dyn ErasedProcess>)>> =
        (0..num_workers).map(|_| Vec::new()).collect();
    let mut loads = vec![0u64; num_workers];
    for (idx, module) in order {
        // Drop onto the currently lightest group; ties break to the lowest index.
        let target = (0..num_workers).min_by_key(|&i| loads[i]).unwrap_or(0);
        loads[target] += module.cost_hint() as u64;
        groups[target].push((idx, module));
    }
    groups
}
