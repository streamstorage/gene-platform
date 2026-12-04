use super::super::super::sequence::{Process, Sequence};
use super::super::config::{Limits, LimitsExt};
use super::super::format::java_format_double;
use super::super::java_hashmap;
use super::QCModule;
use dashmap::DashMap;
use std::fmt::Write;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Maximum number of unique sequences to track
const OBSERVATION_CUTOFF: usize = 100_000;

#[derive(Clone)]
pub struct OverRepresentedData {
    /// Map of truncated sequence -> count
    pub(crate) sequences: Arc<DashMap<String, u64>>,
    /// Maximum 100000 unique sequences tracked
    unique_sequence_count: Arc<AtomicUsize>,
    frozen: Arc<AtomicBool>,
    /// Total number of sequences processed
    pub(crate) count: u64,
    /// Total count at the point where we reached the unique sequence limit
    pub(crate) count_at_unique_limit: u64,

    contaminants: Vec<Contaminant>,
    computed: Option<ComputedData>,
}

impl OverRepresentedData {
    fn new(contaminants: Vec<Contaminant>) -> Self {
        Self {
            sequences: Arc::new(DashMap::new()),
            unique_sequence_count: Arc::new(AtomicUsize::new(0)),
            frozen: Arc::new(AtomicBool::new(false)),
            count: 0,
            count_at_unique_limit: 0,
            contaminants,
            computed: None,
        }
    }
}

impl std::ops::Add for OverRepresentedData {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self {
            sequences: self.sequences,
            unique_sequence_count: self.unique_sequence_count,
            frozen: self.frozen,
            count: self.count + rhs.count,
            count_at_unique_limit: self.count_at_unique_limit + rhs.count_at_unique_limit,
            contaminants: self.contaminants,
            computed: None,
        }
    }
}

/// Result of contaminant matching for an overrepresented sequence.
#[derive(Clone)]
struct ContaminantHit {
    name: String,
    length: usize,
    percent_id: usize,
}

impl ContaminantHit {
    /// Returns true if this hit is better (longer match or higher identity at same length)
    /// than `other`, or if `other` is None.
    /// Replicates the comparison logic used throughout Contaminant.findMatch().
    fn is_better_than(&self, other: &Option<ContaminantHit>) -> bool {
        match other {
            None => true,
            Some(b) => {
                self.length > b.length
                    || (self.length == b.length && self.percent_id > b.percent_id)
            }
        }
    }
}

impl std::fmt::Display for ContaminantHit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Format matches ContaminantHit.toString()
        write!(
            f,
            "{} ({}% over {}bp)",
            self.name, self.percent_id, self.length
        )
    }
}

/// A single overrepresented sequence entry for reporting.
#[derive(Clone)]
struct OverrepresentedSeq {
    seq: String,
    count: u64,
    percentage: f64,
    contaminant_hit: Option<ContaminantHit>,
}

/// A contaminant entry loaded from the contaminant list.
#[derive(Clone)]
struct Contaminant {
    name: String,
    forward: Vec<u8>,
    reverse: Vec<u8>,
}

impl Contaminant {
    fn new(name: &str, sequence: &str) -> Self {
        let forward: Vec<u8> = sequence.to_uppercase().bytes().collect();
        // Reverse complement computed exactly as in Contaminant.java
        let mut reverse = vec![0u8; forward.len()];
        for (c, &base) in forward.iter().enumerate() {
            let rev_pos = (forward.len() - 1) - c;
            reverse[rev_pos] = match base {
                b'G' => b'C',
                b'A' => b'T',
                b'T' => b'A',
                b'C' => b'G',
                _ => base,
            };
        }
        Contaminant {
            name: name.to_string(),
            forward,
            reverse,
        }
    }

    /// Replicates Contaminant.findMatch() - for short sequences (<20bp, >=8bp)
    /// checks if query is a substring of the contaminant. For longer sequences, slides with
    /// 1 mismatch tolerance and requires >=20bp match length.
    fn find_match(&self, query: &str) -> Option<ContaminantHit> {
        let query_upper = query.to_uppercase();

        // Special case for short queries (8-19bp) - exact substring match
        if query_upper.len() < 20 && query_upper.len() >= 8 {
            let forward_str = std::str::from_utf8(&self.forward).unwrap_or("");
            let reverse_str = std::str::from_utf8(&self.reverse).unwrap_or("");

            if forward_str.contains(&query_upper) {
                return Some(ContaminantHit {
                    name: self.name.clone(),
                    length: query_upper.len(),
                    percent_id: 100,
                });
            }
            if reverse_str.contains(&query_upper) {
                return Some(ContaminantHit {
                    name: self.name.clone(),
                    length: query_upper.len(),
                    percent_id: 100,
                });
            }
        }

        let q: Vec<u8> = query_upper.bytes().collect();
        let mut best_hit: Option<ContaminantHit> = None;

        // Check forward strand with sliding window and 1 mismatch tolerance
        best_hit = Self::find_strand_match(&self.forward, &q, best_hit, &self.name);
        best_hit = Self::find_strand_match(&self.reverse, &q, best_hit, &self.name);

        best_hit
    }

    fn find_strand_match(
        ca: &[u8],
        cb: &[u8],
        mut best_hit: Option<ContaminantHit>,
        name: &str,
    ) -> Option<ContaminantHit> {
        let min_offset = -(ca.len() as isize - 20);
        let max_offset = cb.len() as isize - 20;

        for offset in min_offset..max_offset {
            if let Some(hit) = Self::find_match_at_offset(ca, cb, offset, name)
                && hit.is_better_than(&best_hit)
            {
                best_hit = Some(hit);
            }
        }
        best_hit
    }

    /// Replicates the private findMatch(char[], char[], int, int) method.
    fn find_match_at_offset(
        ca: &[u8],
        cb: &[u8],
        offset: isize,
        name: &str,
    ) -> Option<ContaminantHit> {
        let mut best_hit: Option<ContaminantHit> = None;
        let mut mismatch_count: usize = 0;
        // Use isize to avoid underflow when offset causes start > end
        let mut start: isize = 0;
        let mut end: isize = 0;

        // index i used to access both ca[i] and cb[i+offset]
        for (i, &ca_byte) in ca.iter().enumerate() {
            let j = i as isize + offset;
            if j < 0 {
                start = i as isize + 1;
                continue;
            }
            if j >= cb.len() as isize {
                break;
            }

            if ca_byte == cb[j as usize] {
                end = i as isize;
            } else {
                mismatch_count += 1;
                if mismatch_count > 1 {
                    // Check if match so far is worth recording (>20bp)
                    if end >= start {
                        let match_len = (1 + end - start) as usize;
                        if match_len > 20 {
                            let id = ((match_len - (mismatch_count - 1)) * 100) / match_len;
                            let candidate = ContaminantHit {
                                name: name.to_string(),
                                length: match_len,
                                percent_id: id,
                            };
                            if candidate.is_better_than(&best_hit) {
                                best_hit = Some(candidate);
                            }
                        }
                    }
                    start = i as isize + 1;
                    end = i as isize + 1;
                    mismatch_count = 0;
                }
            }
        }

        // Check final stretch
        if end < start {
            return best_hit;
        }
        let match_len = (1 + end - start) as usize;
        if match_len > 20 {
            let id = ((match_len - mismatch_count) * 100) / match_len;
            let candidate = ContaminantHit {
                name: name.to_string(),
                length: match_len,
                percent_id: id,
            };
            if candidate.is_better_than(&best_hit) {
                best_hit = Some(candidate);
            }
        }

        best_hit
    }
}

/// Find the best contaminant match for a query sequence.
/// Replicates ContaminentFinder.findContaminantHit()
fn find_contaminant_hit(query: &str, contaminants: &[Contaminant]) -> Option<ContaminantHit> {
    let mut best_hit: Option<ContaminantHit> = None;

    for contaminant in contaminants {
        if let Some(hit) = contaminant.find_match(query)
            && hit.is_better_than(&best_hit)
        {
            best_hit = Some(hit);
        }
    }

    best_hit
}

impl QCModule for OverRepresentedData {
    fn name(&self) -> &str {
        "Overrepresented sequences"
    }

    fn calc(&mut self, limits: &Limits) -> io::Result<()> {
        let warn_threshold = limits.threshold("overrepresented\twarn", 0.1);

        let total_count = self.count;

        let mut keepers: Vec<OverrepresentedSeq> = Vec::new();

        for entry in self.sequences.iter() {
            let seq = entry.key();
            let count = *entry.value();
            let percentage = (count as f64 / total_count as f64) * 100.0;
            if percentage > warn_threshold {
                let hit = find_contaminant_hit(seq, &self.contaminants);
                keepers.push(OverrepresentedSeq {
                    seq: seq.clone(),
                    count,
                    percentage,
                    contaminant_hit: hit,
                });
            }
        }

        // JAVA COMPAT: Java's stable sort by count leaves ties in `HashMap<String, Long>` order.
        let capacity = java_hashmap::table_capacity(self.sequences.len());
        keepers.sort_by_cached_key(|k| {
            let bucket = java_hashmap::bucket(java_hashmap::string_hash(&k.seq), capacity);
            (std::cmp::Reverse(k.count), bucket, k.seq.clone())
        });

        self.computed = Some(ComputedData {
            keepers,
            error_threshold: limits.threshold("overrepresented\terror", 1.0),
            ignored: limits.is_ignored("overrepresented"),
        });

        Ok(())
    }

    fn ignore_in_report(&self) -> bool {
        self.computed.as_ref().unwrap().ignored
    }

    fn raises_error(&self) -> bool {
        let computed = self.computed.as_ref().unwrap();
        computed
            .keepers
            .first()
            .is_some_and(|s| s.percentage > computed.error_threshold)
    }

    fn raises_warning(&self) -> bool {
        let computed = self.computed.as_ref().unwrap();
        // Any overrepresented sequence triggers a warning
        !computed.keepers.is_empty()
    }

    fn content_msg(&self) -> Option<String> {
        let computed = self.computed.as_ref().unwrap();
        if computed.keepers.is_empty() {
            Some("No overrepresented sequences".to_string())
        } else {
            None
        }
    }

    fn content_table(&self) -> Option<String> {
        let computed = self.computed.as_ref().unwrap();
        if computed.keepers.is_empty() {
            return None;
        }
        let mut writer = String::new();
        let _ = writeln!(writer, "#Sequence\tCount\tPercentage\tPossible Source");

        for s in &computed.keepers {
            let source = match &s.contaminant_hit {
                Some(hit) => hit.to_string(),
                None => "No Hit".to_string(),
            };
            // JAVA COMPAT: Math.round(p * 100.0) / 100.0, then Double.toString(),
            // so "0.5" not "0.50". f64::round matches Math.round for positives.
            let _ = writeln!(
                writer,
                "{}\t{}\t{}\t{}",
                s.seq,
                s.count,
                java_format_double((s.percentage * 100.0).round() / 100.0),
                source
            );
        }

        Some(writer)
    }

    fn write_text_report(&self, writer: &mut dyn io::Write) -> io::Result<()> {
        let seqs = self.computed.as_ref().unwrap().keepers.clone();

        // When there are no overrepresented sequences, Java writes nothing
        // to the data section (no header, no rows). The header is only output when
        // writeTable() is called, which is skipped when overrepresntedSeqs.length == 0.
        if seqs.is_empty() {
            return Ok(());
        }

        writeln!(writer, "#Sequence\tCount\tPercentage\tPossible Source")?;
        for s in seqs {
            let source = match &s.contaminant_hit {
                Some(hit) => hit.to_string(),
                None => "No Hit".to_string(),
            };
            // JAVA COMPAT: Math.round(p * 100.0) / 100.0, then Double.toString(),
            // so "0.5" not "0.50". f64::round matches Math.round for positives.
            writeln!(
                writer,
                "{}\t{}\t{}\t{}",
                s.seq,
                s.count,
                java_format_double((s.percentage * 100.0).round() / 100.0),
                source
            )?;
        }

        Ok(())
    }
}

#[derive(Clone)]
pub struct OverrepresentedSequences {
    data: OverRepresentedData,

    dup_length: usize,
}

impl OverrepresentedSequences {
    pub fn new(dup_length: usize, contaminant_entries: &[(String, String)]) -> Self {
        let contaminants: Vec<Contaminant> = contaminant_entries
            .iter()
            .map(|(name, seq)| Contaminant::new(name, seq))
            .collect();
        Self {
            data: OverRepresentedData::new(contaminants),
            dup_length,
        }
    }
}

impl Process for OverrepresentedSequences {
    type Value = OverRepresentedData;

    fn clone_box(&self) -> Box<dyn Process<Value = Self::Value>> {
        Box::new(self.clone())
    }

    fn cost_hint(&self) -> u32 {
        4
    }

    fn process(&mut self, sequence: &Sequence) {
        self.data.count += 1;

        // Truncate sequence to dup_length or 50bp if longer than 50
        // Safety: sequence bytes are ASCII (uppercased in Sequence::new), so slicing is valid UTF-8
        let seq_bytes = &sequence.sequence;
        let truncate_len = if self.dup_length != 0 && seq_bytes.len() > self.dup_length {
            self.dup_length
        } else if seq_bytes.len() > 50 {
            // Default truncation to 50bp for sequences longer than 50
            50
        } else {
            seq_bytes.len()
        };
        let seq = std::str::from_utf8(&seq_bytes[..truncate_len])
            .unwrap_or("")
            .to_string();

        let entry = self.data.sequences.entry(seq).and_modify(|v| *v += 1);
        // TODO:
        // may not strictly cutoff due to currency
        // but does not impact too much
        if !self.data.frozen.load(Ordering::Relaxed) {
            entry.or_insert_with(|| {
                let v = self
                    .data
                    .unique_sequence_count
                    .fetch_add(1, Ordering::Relaxed);
                if (v + 1) >= OBSERVATION_CUTOFF {
                    self.data.frozen.store(true, Ordering::Relaxed);
                }
                1
            });
            self.data.count_at_unique_limit = self.data.count;
        }
    }

    fn ref_into(&self) -> Self::Value {
        self.data.clone()
    }
}

#[derive(Clone)]
struct ComputedData {
    keepers: Vec<OverrepresentedSeq>,
    error_threshold: f64,
    ignored: bool,
}
