// Per Tile Sequence Quality module
// Corresponds to Modules/PerTileQualityScores.java

use super::super::super::sequence::{Process, Sequence, phred};
use super::super::base_group::BaseGroup;
use super::super::config::{Limits, LimitsExt};
use super::super::format::java_format_double;
use super::super::quality_count::{self, QualityCount};
use super::super::report::charts::tile_graph::{TileGraphData, render_tile_graph};
use super::QCModule;
use std::collections::HashMap;
use std::io;

#[derive(Clone, Default)]
pub struct PerTileQualityScores {
    per_tile_quality_counts: HashMap<i32, Vec<QualityCount>>,
    current_length: usize,
    ignore_in_report: bool,

    data: Option<TileCalculatedData>,
}

impl std::ops::Add for PerTileQualityScores {
    type Output = Self;

    fn add(mut self, rhs: Self) -> Self {
        // TODO:
        // tired
        // in no mood to implement this
        // should not happen
        // raise a PR if met indeed
        if self.current_length != rhs.current_length {
            panic!("unimplemented")
        }

        for (k, v) in rhs.per_tile_quality_counts {
            self.per_tile_quality_counts
                .entry(k)
                .and_modify(|vv| {
                    for (x, y) in vv.iter_mut().zip(v.iter()) {
                        *x += y.to_owned();
                    }
                })
                .or_insert(v);
        }
        Self {
            per_tile_quality_counts: self.per_tile_quality_counts,
            current_length: self.current_length,
            ignore_in_report: self.ignore_in_report || rhs.ignore_in_report,
            data: None,
        }
    }
}

impl PerTileQualityScores {
    /// Replicates `getMean(int tile, int minbp, int maxbp, int offset)`.
    fn get_mean(&self, tile: i32, min_base: usize, max_base: usize, offset: u8) -> f64 {
        let quality_counts = match self.per_tile_quality_counts.get(&tile) {
            Some(qc) => qc,
            None => return 0.0,
        };

        let mut count = 0;
        let mut total = 0.0;

        for qc in &quality_counts[min_base..=max_base] {
            if qc.get_total_count() > 0 {
                count += 1;
                total += qc.get_mean(offset);
            }
        }

        if count > 0 { total / count as f64 } else { 0.0 }
    }
}

impl QCModule for PerTileQualityScores {
    fn name(&self) -> &str {
        "Per tile sequence quality"
    }

    fn calc(&mut self, limits: &Limits) -> io::Result<()> {
        if self.per_tile_quality_counts.is_empty() {
            return Ok(());
        }

        // Collect all QualityCount slices across tiles to find global min/max chars
        let all_counts: Vec<&QualityCount> = self
            .per_tile_quality_counts
            .values()
            .flat_map(|v| v.iter())
            .collect();
        let (min_char, _max_char) = quality_count::calculate_offsets(all_counts);
        // If no quality data, default to the Sanger offset.
        let offset = phred::resolve(None, min_char as u16)
            .map(|e| e.offset)
            .unwrap_or(phred::PhredEncoding::SANGER.offset);

        let groups = BaseGroup::make_base_groups(self.current_length, false, false);

        let mut tile_numbers: Vec<i32> = self.per_tile_quality_counts.keys().copied().collect();
        tile_numbers.sort();

        let mut means = vec![vec![0.0f64; groups.len()]; tile_numbers.len()];
        let mut x_labels = Vec::with_capacity(groups.len());

        for (t, &tile) in tile_numbers.iter().enumerate() {
            for (i, group) in groups.iter().enumerate() {
                if t == 0 {
                    x_labels.push(group.label());
                }
                let min_base = group.lower_count;
                let max_base = group.upper_count;
                means[t][i] = self.get_mean(tile, min_base, max_base, offset);
            }
        }

        // Normalise by subtracting column averages to show deviations
        let mut average_qualities_per_group = vec![0.0f64; groups.len()];
        for tile_means in means.iter().take(tile_numbers.len()) {
            for (avg, &m) in average_qualities_per_group
                .iter_mut()
                .zip(tile_means.iter())
            {
                *avg += m;
            }
        }
        for avg in &mut average_qualities_per_group {
            *avg /= tile_numbers.len() as f64;
        }

        let mut max_deviation: f64 = 0.0;
        // subtract per-group averages from each tile's means
        for (i, &avg) in average_qualities_per_group.iter().enumerate() {
            for tile_means in means.iter_mut().take(tile_numbers.len()) {
                tile_means[i] -= avg;
                if tile_means[i].abs() > max_deviation {
                    max_deviation = tile_means[i].abs();
                }
            }
        }

        self.data = Some(TileCalculatedData {
            tiles: tile_numbers,
            means,
            x_labels,
            max_deviation,
            error_threshold: limits.threshold("tile\terror", 5.0),
            warn_threshold: limits.threshold("tile\twarn", 2.0),
            ignored: limits.is_ignored("tile"),
        });

        Ok(())
    }

    fn ignore_in_report(&self) -> bool {
        // Ignore if flagged, configured to ignore, or no data
        self.ignore_in_report || self.data.as_ref().unwrap().ignored || self.current_length == 0
    }

    fn raises_error(&self) -> bool {
        self.data
            .as_ref()
            .is_some_and(|data| data.max_deviation > data.error_threshold)
    }

    fn raises_warning(&self) -> bool {
        self.data
            .as_ref()
            .is_some_and(|data| data.max_deviation > data.warn_threshold)
    }

    fn content_chart(&self) -> Option<(&str, String)> {
        let data = self.data.as_ref().unwrap();

        // Color scale max is the error threshold from config
        let color_scale_max = data.error_threshold;

        // minY=0, maxY=100 for percentage, matching Java's constructor
        let svg = render_tile_graph(&TileGraphData {
            x_labels: data.x_labels.clone(),
            tiles: data.tiles.clone(),
            tile_base_means: data.means.clone(),
            color_scale_max,
        });

        Some(("Per tile sequence quality", svg))
    }

    fn write_text_report(&self, writer: &mut dyn io::Write) -> io::Result<()> {
        let data = match &self.data {
            Some(d) => d,
            None => return Ok(()),
        };

        // Header and format match Java's makeReport
        writeln!(writer, "#Tile\tBase\tMean")?;

        for (t, &tile) in data.tiles.iter().enumerate() {
            for i in 0..data.means[t].len() {
                writeln!(
                    writer,
                    "{}\t{}\t{}",
                    tile,
                    data.x_labels[i],
                    java_format_double(data.means[t][i]),
                )?;
            }
        }

        Ok(())
    }
}

#[derive(Clone)]
pub struct PerTileSequenceQuality {
    scores: PerTileQualityScores,

    total_count: u64,
    // splitPosition tracks which colon-separated field contains the tile number.
    // -1 means not yet determined.
    split_position: i32,
}

impl Default for PerTileSequenceQuality {
    fn default() -> Self {
        Self {
            scores: PerTileQualityScores::default(),
            total_count: 0,
            split_position: -1,
        }
    }
}

impl Process for PerTileSequenceQuality {
    type Value = PerTileQualityScores;

    fn clone_box(&self) -> Box<dyn Process<Value = Self::Value>> {
        Box::new(self.clone())
    }

    fn cost_hint(&self) -> u32 {
        1
    }

    fn process(&mut self, sequence: &Sequence) {
        if self.scores.ignore_in_report {
            return;
        }

        // Skip zero-length quality strings
        if sequence.quality.is_empty() {
            return;
        }

        self.total_count += 1;

        // Sample all for first 10k reads, then every 10th
        if self.total_count > 10000 && !self.total_count.is_multiple_of(10) {
            return;
        }

        // Parse tile ID from read header.
        // Use nth() on the split iterator to avoid allocating a Vec per sequence.
        if self.split_position < 0 {
            let field_count = sequence.id.split(':').count();
            if field_count >= 7 {
                // 1.8+ format, tile at position 4
                self.split_position = 4;
            } else if field_count >= 5 {
                // Older format, tile at position 2
                self.split_position = 2;
            } else {
                // Can't get a tile from this header
                self.scores.ignore_in_report = true;
                return;
            }
        }

        let tile = match sequence
            .id
            .split(':')
            .nth(self.split_position as usize)
            .and_then(|f| f.parse::<i32>().ok())
        {
            Some(t) => t,
            None => {
                self.scores.ignore_in_report = true;
                return;
            }
        };

        let qual = &sequence.quality;

        // Grow all existing tile arrays if quality string is longer
        if self.scores.current_length < qual.len() {
            for qc_vec in self.scores.per_tile_quality_counts.values_mut() {
                qc_vec.resize_with(qual.len(), QualityCount::default);
            }
            self.scores.current_length = qual.len();
        }

        // Add new tile if not seen, with check for too many tiles
        if !self.scores.per_tile_quality_counts.contains_key(&tile) {
            if self.scores.per_tile_quality_counts.len() > 2500 {
                // Too many tiles, give up
                log::info!(
                    "Too many tiles (>2500) so giving up trying to do per-tile qualities since we're probably parsing the file wrongly"
                );
                self.scores.ignore_in_report = true;
                self.scores.per_tile_quality_counts.clear();
                return;
            }

            let mut quality_counts = Vec::new();
            quality_counts.resize_with(self.scores.current_length, QualityCount::default);
            self.scores
                .per_tile_quality_counts
                .insert(tile, quality_counts);
        }

        let quality_counts = self.scores.per_tile_quality_counts.get_mut(&tile).unwrap();

        for (i, &q) in qual.iter().enumerate() {
            quality_counts[i].add_value(q);
        }
    }

    fn ref_into(&self) -> Self::Value {
        self.scores.to_owned()
    }
}

#[derive(Clone)]
struct TileCalculatedData {
    tiles: Vec<i32>,
    means: Vec<Vec<f64>>,
    x_labels: Vec<String>,
    max_deviation: f64,
    error_threshold: f64,
    warn_threshold: f64,
    ignored: bool,
}
