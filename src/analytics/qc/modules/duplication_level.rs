use super::super::config::{Limits, LimitsExt};
use super::super::format::java_format_double;
use super::super::java_hashmap;
use super::super::report::charts::CHART_WIDTH;
use super::super::report::charts::line_graph::{LineGraphData, render_line_graph};
use super::QCModule;
use super::overrepresented_seqs::OverRepresentedData;
use dashmap::DashMap;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

pub struct DuplicationLevel {
    /// Map of truncated sequence -> count
    sequences: Arc<DashMap<String, u64>>,
    count: u64,
    /// Total count at the point where we reached the unique sequence limit
    count_at_unique_limit: u64,
    // Lazily computed
    computed: Option<ComputedLevels>,
}

struct ComputedLevels {
    total_percentages: [f64; 16],
    percent_different_seqs: f64,
    error_threshold: f64,
    warn_threshold: f64,
    ignored: bool,
}

/// The 16 duplication level labels, matching DuplicationLevel.java
const LABELS: [&str; 16] = [
    "1", "2", "3", "4", "5", "6", "7", "8", "9", ">10", ">50", ">100", ">500", ">1k", ">5k", ">10k",
];

impl From<OverRepresentedData> for DuplicationLevel {
    fn from(value: OverRepresentedData) -> Self {
        Self {
            sequences: value.sequences,
            count: value.count,
            count_at_unique_limit: value.count_at_unique_limit,
            computed: None,
        }
    }
}

/// Replicates getCorrectedCount() from DuplicationLevel.java.
/// Corrects observed counts to account for sequences that might have been missed
/// because we stopped adding new unique sequences after the observation cutoff.
fn get_corrected_count(
    count_at_limit: u64,
    total_count: u64,
    duplication_level: u64,
    number_of_observations: u64,
) -> f64 {
    // Bail out early if we saw all sequences
    if count_at_limit == total_count {
        return number_of_observations as f64;
    }

    // If not enough sequences left to hide another sequence with this count
    if total_count - number_of_observations < count_at_limit {
        return number_of_observations as f64;
    }

    // Calculate probability of NOT seeing a sequence with this duplication
    // level within the first countAtLimit sequences
    let mut p_not_seeing_at_limit: f64 = 1.0;

    // Probability below which we stop caring (won't change count by 0.01)
    let limit_of_caring =
        1.0 - (number_of_observations as f64 / (number_of_observations as f64 + 0.01));

    for i in 0..count_at_limit {
        p_not_seeing_at_limit *=
            ((total_count - i) - duplication_level) as f64 / (total_count - i) as f64;

        if p_not_seeing_at_limit < limit_of_caring {
            p_not_seeing_at_limit = 0.0;
            break;
        }
    }

    // Invert to get chance of seeing, then scale up
    let p_seeing_at_limit = 1.0 - p_not_seeing_at_limit;
    number_of_observations as f64 / p_seeing_at_limit
}

/// JAVA COMPAT: Java sums corrected counts in `HashMap<Long, Double>` order, and
/// float addition is order-sensitive.
fn sort_in_java_hashmap_order(entries: &mut [(u64, f64)]) {
    let capacity = java_hashmap::table_capacity(entries.len());
    entries.sort_unstable_by_key(|&(key, _)| {
        (
            java_hashmap::bucket(java_hashmap::long_hash(key), capacity),
            key,
        )
    });
}

impl QCModule for DuplicationLevel {
    fn name(&self) -> &str {
        "Sequence Duplication Levels"
    }

    fn calc(&mut self, limits: &Limits) -> io::Result<()> {
        let mut total_percentages = [0.0f64; 16];

        // Collate how many unique sequences have each duplication count
        let mut collated_counts: HashMap<u64, u64> = HashMap::new();
        for entry in self.sequences.iter() {
            *collated_counts.entry(*entry.value()).or_insert(0) += 1;
        }

        // Apply statistical correction to each duplication level
        let mut corrected_counts: Vec<(u64, f64)> = collated_counts
            .into_iter()
            .map(|(dup_level, num_observations)| {
                let corrected = get_corrected_count(
                    self.count_at_unique_limit,
                    self.count,
                    dup_level,
                    num_observations,
                );
                (dup_level, corrected)
            })
            .collect();
        sort_in_java_hashmap_order(&mut corrected_counts);

        // Calculate raw and deduplicated totals from corrected counts
        let mut dedup_total: f64 = 0.0;
        let mut raw_total: f64 = 0.0;

        for &(dup_level, count) in &corrected_counts {
            dedup_total += count;
            raw_total += count * dup_level as f64;

            // Map duplication level to one of 16 bins
            let temp_dup_slot = dup_level as i64 - 1;

            // The dupSlot < 0 is a kludge to handle duplication levels > 2^31
            let dup_slot: usize = if !(0..=9999).contains(&temp_dup_slot) {
                15
            } else if temp_dup_slot > 4999 {
                14
            } else if temp_dup_slot > 999 {
                13
            } else if temp_dup_slot > 499 {
                12
            } else if temp_dup_slot > 99 {
                11
            } else if temp_dup_slot > 49 {
                10
            } else if temp_dup_slot > 9 {
                9
            } else {
                temp_dup_slot as usize
            };

            total_percentages[dup_slot] += count * dup_level as f64;
        }

        // JAVA COMPAT: no zero guard, so empty input gives NaN like Java.
        for tp in &mut total_percentages {
            *tp = *tp / raw_total * 100.0;
        }

        // percentDifferentSeqs = (dedupTotal/rawTotal)*100
        let percent_different_seqs = if raw_total == 0.0 {
            100.0
        } else {
            (dedup_total / raw_total) * 100.0
        };

        self.computed = Some(ComputedLevels {
            total_percentages,
            percent_different_seqs,
            error_threshold: limits.threshold("duplication\terror", 50.0),
            warn_threshold: limits.threshold("duplication\twarn", 70.0),
            ignored: limits.is_ignored("duplication"),
        });

        Ok(())
    }

    fn ignore_in_report(&self) -> bool {
        self.computed.as_ref().unwrap().ignored
    }

    fn raises_error(&self) -> bool {
        let computed = self.computed.as_ref().unwrap();
        // Error if percent different seqs is BELOW the threshold
        computed.percent_different_seqs < computed.error_threshold
    }

    fn raises_warning(&self) -> bool {
        let computed = self.computed.as_ref().unwrap();
        // Warning if percent different seqs is BELOW the threshold
        computed.percent_different_seqs < computed.warn_threshold
    }

    fn content_chart(&self) -> Option<(&str, String)> {
        let computed = self.computed.as_ref().unwrap();

        // Java uses fixed maxCount=100 (percentage scale 0-100%), not dynamic
        let max_count = 100.0_f64;

        let labels: Vec<String> = LABELS.iter().map(|&l| l.to_string()).collect();

        // Title uses Java's DecimalFormat("#.##") — up to 2 decimals, trailing zeros stripped
        let pct_str = format!("{:.2}", computed.percent_different_seqs);
        let pct_str = pct_str.trim_end_matches('0').trim_end_matches('.');
        let title = format!("Percent of seqs remaining if deduplicated {}%", pct_str);

        let svg = render_line_graph(&LineGraphData {
            width: CHART_WIDTH,
            data: vec![computed.total_percentages.to_vec()],
            min_y: 0.0,
            max_y: max_count,
            x_label: "Sequence Duplication Level".to_string(),
            series_names: vec!["% Total sequences".to_string()],
            x_categories: labels,
            title,
        });

        Some(("Duplication level graph", svg))
    }

    fn write_text_report(&self, writer: &mut dyn io::Write) -> io::Result<()> {
        let computed = self.computed.as_ref().unwrap();

        // First line is the total deduplicated percentage
        writeln!(
            writer,
            "#Total Deduplicated Percentage\t{}",
            java_format_double(computed.percent_different_seqs)
        )?;
        // Header for the duplication level data
        writeln!(writer, "#Duplication Level\tPercentage of total")?;

        // Iterate labels and percentages together
        for (i, (label_str, tp)) in LABELS
            .iter()
            .zip(computed.total_percentages.iter())
            .enumerate()
        {
            let label = if i == 15 {
                format!("{}+", label_str)
            } else {
                label_str.to_string()
            };
            writeln!(writer, "{}\t{}", label, java_format_double(*tp))?;
        }

        Ok(())
    }
}
