//! What a `--skip-to` resume must match, and where it is recorded.
//!
//! The chunk directory is built by two producers in sequence, and each one
//! records its own identity once its chunks are on disk:
//!
//! - [`PbfCheckpoint`] (`checkpoint.txt`) is written after phase12 flushes.
//!   It records what produced the PBF chunks - the input hash, the producer
//!   config and the chunk codec - plus what phase12 derived: the data
//!   extent, the PBF chunk count and the effective paths. Phase12 reads no
//!   ocean input, so no ocean identity belongs here.
//! - [`ChunkCompletion`] (`chunks_complete.json`) is written after the ocean
//!   phase and the final flush. It proves the chunk set is complete and
//!   records what produced the ocean chunks, and names the ocean full-fill
//!   span file (`ocean_fill_spans.bin`) by span count and digest.
//!
//! Every resume is admitted against the PBF record. `--skip-to ocean`
//! re-runs the ocean, so it may change the ocean freely: it clears the
//! completion record before touching the chunk set and the run writes a new
//! one when its ocean pass completes. `--skip-to sort` and `assemble` reuse
//! the ocean chunks too, so they also require the completion record and its
//! ocean identity to match this run.
//!
//! The bounds, chunk counts and effective paths are inherited, never
//! compared: they are outputs of the producer, not settings of the run.

use serde::{Deserialize, Serialize};

use super::{PipelineError, ResumeRefusal, SkipTo};
use crate::geometry::projection::MercBbox;
use crate::ocean::fills::FillSpans;
use crate::ocean::{OceanSourceKey, Xxh128};
use crate::sort::ChunkCompression;
use crate::telemetry::emit_counter;

const CHECKPOINT_FILE: &str = "checkpoint.txt";
const COMPLETION_FILE: &str = "chunks_complete.json";
const FILL_SPANS_FILE: &str = "ocean_fill_spans.bin";

/// v16 changes no field, only what a recorded fanout cap means: the cap is
/// evaluated once per polygon match over the union of every world copy and
/// relation component, where v15 chunks capped each copy and component on
/// its own. A v15 checkpoint with caps names the same config over chunks
/// built the old way, so it is refused rather than reused.
///
/// v15 replaces geometry commands with typed parts and absolute points in
/// the sort payload, and persists the logical record order in chunk headers.
///
/// v12 changes no field: the sort-record kind dictionary gained `cliff` and
/// `sports_center`, so those kinds now encode as interned ids instead of
/// inline strings. Old chunks would still decode, but their payload bytes
/// differ, and equal sort keys tie-break on payload bytes.
///
/// v11 splits the record by producer: the PBF checkpoint carries no ocean
/// identity, and the ocean chunks' identity moved to the completion record
/// written after the ocean phase, which replaced the bare `sort_chunks.count`.
/// That identity is the ocean source key plus whether the run emitted only
/// the artifact's boundary band; the artifact's compression level and the
/// low-zoom selection are no longer recorded, because the chunks hold
/// geometry that neither changes (the selection is a function of the source
/// key and the zoom window).
///
/// v10 changes no field, only what the recorded identity means: computed
/// ocean constructs each pass on its canonical grid (z7 and z14, roots at
/// the pass's first zoom) and the window only truncates emission, and an
/// artifact-served run judges band ownership on both pass grids whatever the
/// spelling. A v9 checkpoint from a narrowed window, or from a single
/// `z0-z14` shapefile against an artifact, carries the same keys and producer
/// config over chunks built the old way, so it is refused rather than reused.
///
/// v9 recorded ocean mode, low-zoom source, and source identity through the
/// serde-tagged contract shared with provenance. v8 includes inline way
/// coordinates in the checkpoint extent for locations-on-ways inputs, whose
/// producer may omit untagged node elements. v7 is the first JSON encoding,
/// recording the input hash, the producer config, effective paths, and the
/// sort chunk storage codec. v6 added computed-ocean source identity; v5
/// recorded computed ocean as the bare string "computed", so chunks built
/// from one shapefile could be reused by a resume naming another. v4 and
/// earlier were whitespace-positional, where a miscount is a silent
/// misparse. None of them is accepted; re-run a full tilegen.
///
/// The version moves whenever chunks built under unchanged recorded identity
/// would differ. It is shared by both records.
///
/// v18: `water_lines` records carry the OSM `layer` tag as their sort-key
/// paint rank. Older chunks hold rank 0 for every waterway and would
/// silently drop that order on resume.
///
/// v19: a way whose first and last refs are one node reads its own `area`
/// tag even when it has too few points to be a ring, so `area=yes` drops
/// its lines. Older chunks still hold those lines.
///
/// v20: the sort-key rank widens to 16 bits (tile, layer and rank fields
/// all move), and `streets` and `street_polygons` rank by the elevation-major
/// z-order over the OSM `layer` tag. Older chunks carry the 8-bit layout,
/// which their chunk magic also refuses.
///
/// v21: every chunk file uses the sectioned layout with per-section bucket
/// directories, and compressed sections are runs of framed blocks. Older
/// chunks (whole-file and unindexed multi-file layouts) are refused by
/// their chunk magic as well.
///
/// v22: projection and area math run through the pure-Rust `libm` crate
/// (`geometry::math`) instead of the host C library. Older chunks hold
/// projected coordinates, `way_area` bits and area-derived label zooms
/// computed by whatever libm the producing host had.
///
/// v23: ocean full fills leave the sort chunks for a span file beside them
/// (`ocean_fill_spans.bin`), which the completion record names by span count
/// and digest. Older ocean chunks hold the fills as records and have no
/// span file.
///
/// v25: the profile follows Shortbread 1.0's POI, building and land
/// definitions. Attribute key ids 47 to 51 are replaced by `dummy` at 47 and
/// the `cliff` kind leaves the dictionary, moving `sports_center` to 129.
///
/// v26: water_polygons, sites and disputed boundaries follow Shortbread 1.0.
/// Dictionary id 2 changes from `riverbank` to `school` and `sports_center`
/// leaves it, sites emitting the interned `sports_centre`.
///
/// v27: boundary lines come only from `type=boundary` parent relations, and
/// `landuse=reservoir` and `basin` win water_polygons kind over every other
/// row. The dictionary is unchanged.
///
/// v28: the profile (Shortbread 1.0 or 1.1) joins the producer config.
/// The dictionary appends `drain` at 129 and attribute keys `motorcar` (48)
/// and `foot` (49); a 1.0 run's records are unchanged.
pub(super) const CHECKPOINT_VERSION: u32 = 28;

/// What produced the PBF chunks, and what phase12 derived from the input.
///
/// Chunks on disk are the product of one PBF and one producer config, and
/// nothing in a later invocation reveals either. Resuming against a different
/// input, or a different zoom range or fanout cap, silently mixes two
/// contracts into one archive and then stamps it with provenance describing
/// only the second - the metadata would be confidently wrong, which is worse
/// than absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PbfCheckpoint {
    version: u32,
    /// Data extent in Mercator, `[min_x, min_y, max_x, max_y]`, with the
    /// ocean overlap buffer. Feeds ocean selection and the header bounds.
    bounds: [f64; 4],
    /// Chunks phase12 wrote; `--skip-to ocean` keeps exactly these.
    pub(crate) chunks: usize,
    pub(crate) input_xxh3_128: Xxh128,
    /// `provenance::producer_config` of the run that wrote the chunks.
    /// Compared as JSON so the float factor needs no float-equality dance
    /// and a mismatch names the field.
    pub(crate) producer_config: serde_json::Value,
    /// Storage format, not producer provenance, but readers must match it to
    /// decode the files: single-partition chunk files carry no codec magic.
    pub(crate) sort_chunk_compression: ChunkCompression,
    pub(crate) effective: crate::provenance::Effective,
}

impl PbfCheckpoint {
    pub(crate) fn new(
        bounds: &MercBbox,
        chunks: usize,
        input_xxh3_128: Xxh128,
        producer_config: serde_json::Value,
        sort_chunk_compression: ChunkCompression,
        effective: crate::provenance::Effective,
    ) -> Self {
        Self {
            version: CHECKPOINT_VERSION,
            bounds: [bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y],
            chunks,
            input_xxh3_128,
            producer_config,
            sort_chunk_compression,
            effective,
        }
    }

    pub(crate) fn bounds(&self) -> MercBbox {
        let [min_x, min_y, max_x, max_y] = self.bounds;
        MercBbox {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    pub(crate) fn save(&self, tmp_dir: &std::path::Path) -> Result<(), PipelineError> {
        write_json(&tmp_dir.join(CHECKPOINT_FILE), self)
    }

    pub(crate) fn load(tmp_dir: &std::path::Path) -> Result<Self, PipelineError> {
        let path = tmp_dir.join(CHECKPOINT_FILE);
        let content = read_record(&path, || {
            emit_counter("resume_refusal_missing_checkpoint", 1);
            PipelineError::resume(
                ResumeRefusal::MissingCheckpoint,
                format!(
                    "no checkpoint in {} (run a full tilegen first)",
                    tmp_dir.display()
                ),
            )
        })?;
        parse_versioned(&content).ok_or_else(|| {
            emit_counter("resume_refusal_stale_checkpoint", 1);
            PipelineError::resume(
                ResumeRefusal::MalformedCheckpoint,
                format!(
                    "checkpoint in {} predates v{CHECKPOINT_VERSION} or is malformed; \
                     re-run a full tilegen to regenerate it",
                    tmp_dir.display()
                ),
            )
        })
    }
}

/// What produced the ocean chunks.
///
/// A computed run emits every ocean tile; an artifact-served run emits only
/// the boundary band and leaves the interior to the artifact, so the two
/// chunk sets differ under the same source key. The artifact's compression
/// level is deliberately absent: chunks hold geometry, not encoded tiles,
/// and the artifact itself is admitted against this run's level at entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum OceanChunks {
    None,
    Computed { source_key: OceanSourceKey },
    Band { source_key: OceanSourceKey },
}

/// The ocean full-fill span file a completion record vouches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FillSpansRecord {
    spans: usize,
    xxh3_128: Xxh128,
}

impl FillSpansRecord {
    /// The record of a run with no full fills.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            spans: 0,
            xxh3_128: Xxh128::from_bytes(&[]),
        }
    }

    /// Writes `fills` beside the chunks and returns the record naming it.
    /// Called before the completion record is saved, so a completion never
    /// names a span file that is not on disk.
    pub(crate) fn save(
        tmp_dir: &std::path::Path,
        fills: &FillSpans,
    ) -> Result<Self, PipelineError> {
        let bytes = fills.to_bytes();
        let path = tmp_dir.join(FILL_SPANS_FILE);
        std::fs::write(&path, &bytes).map_err(|error| {
            PipelineError::io(format!("could not write {}", path.display()), error)
        })?;
        Ok(Self {
            spans: fills.len(),
            xxh3_128: Xxh128::from_bytes(&bytes),
        })
    }

    /// Reads the span file back, refusing one that is not the file this
    /// record names.
    pub(crate) fn load(self, tmp_dir: &std::path::Path) -> Result<FillSpans, PipelineError> {
        let path = tmp_dir.join(FILL_SPANS_FILE);
        let refuse = |detail: String| {
            emit_counter("resume_refusal_fill_spans", 1);
            PipelineError::resume(
                ResumeRefusal::MalformedCompletion,
                format!(
                    "ocean fill span file {}: {detail}; --skip-to sort or assemble is unsafe; \
                     rerun from --skip-to ocean or do a full tilegen",
                    path.display()
                ),
            )
        };
        // A missing file refuses the resume; any other read failure is the
        // OS's, and says nothing about whether the file is sound.
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(refuse("it is missing".into()));
            }
            Err(error) => {
                return Err(PipelineError::io(
                    format!("could not read {}", path.display()),
                    error,
                ));
            }
        };
        if Xxh128::from_bytes(&bytes) != self.xxh3_128 {
            return Err(refuse(
                "its digest does not match the completion record".into(),
            ));
        }
        let fills = FillSpans::from_bytes(&bytes).map_err(|error| refuse(error.to_string()))?;
        if fills.len() != self.spans {
            return Err(refuse(
                "its span count does not match the completion record".into(),
            ));
        }
        Ok(fills)
    }
}

/// Proof that the ocean phase and the final flush completed, and over what.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChunkCompletion {
    version: u32,
    /// Total chunks, PBF and ocean, checked against the directory scan.
    pub(crate) chunks: usize,
    pub(crate) ocean: OceanChunks,
    /// The ocean full fills, which live beside the chunks rather than in
    /// them.
    pub(crate) fill_spans: FillSpansRecord,
}

impl ChunkCompletion {
    pub(crate) fn new(chunks: usize, ocean: OceanChunks, fill_spans: FillSpansRecord) -> Self {
        Self {
            version: CHECKPOINT_VERSION,
            chunks,
            ocean,
            fill_spans,
        }
    }

    pub(crate) fn save(&self, tmp_dir: &std::path::Path) -> Result<(), PipelineError> {
        write_json(&tmp_dir.join(COMPLETION_FILE), self)
    }

    /// A skip-to-sort/assemble resume requires proof that the ocean pass
    /// finished. The record is written only after that pass; absence or
    /// corruption means the chunk set may be partial and must not be
    /// assembled.
    pub(crate) fn load(tmp_dir: &std::path::Path) -> Result<Self, PipelineError> {
        let path = tmp_dir.join(COMPLETION_FILE);
        let content = read_record(&path, || {
            emit_counter("resume_refusal_missing_sort_chunk_count", 1);
            PipelineError::resume(
                ResumeRefusal::MissingCompletion,
                format!(
                    "chunk completion record {} is missing; the ocean phase may not have completed, so \
                     --skip-to sort or assemble is unsafe; rerun from --skip-to ocean or do a full tilegen",
                    path.display()
                ),
            )
        })?;
        parse_versioned(&content).ok_or_else(|| {
            emit_counter("resume_refusal_invalid_sort_chunk_count", 1);
            PipelineError::resume(
                ResumeRefusal::MalformedCompletion,
                format!(
                    "chunk completion record {} is invalid or predates v{CHECKPOINT_VERSION}; \
                     --skip-to sort or assemble is unsafe; rerun from --skip-to ocean or do a full tilegen",
                    path.display()
                ),
            )
        })
    }

    /// Invalidate a previous completion record before the chunk set changes.
    /// A failed ocean pass must leave no record that makes its partial
    /// output appear complete.
    pub(crate) fn clear(tmp_dir: &std::path::Path) -> Result<(), PipelineError> {
        let path = tmp_dir.join(COMPLETION_FILE);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                emit_counter("resume_refusal_sort_chunk_count_clear", 1);
                Err(PipelineError::io(
                    format!(
                        "could not clear prior chunk completion record {} before changing the chunk set",
                        path.display()
                    ),
                    error,
                ))
            }
        }
    }
}

/// This run's side of every resume comparison.
pub(crate) struct RunIdentity {
    pub(crate) input_xxh3_128: Xxh128,
    pub(crate) producer_config: serde_json::Value,
    pub(crate) sort_chunk_compression: ChunkCompression,
    pub(crate) ocean: OceanChunks,
}

/// The records an admitted resume inherits.
pub(crate) struct Resume {
    pub(crate) pbf: PbfCheckpoint,
    /// The completion record, present exactly for `sort` and `assemble`.
    pub(crate) completion: Option<ChunkCompletion>,
}

/// Admit a resume at `skip`, or refuse it with the reason. The one place a
/// resume is compared against the run; each record is read once.
///
/// The producing build is deliberately neither recorded nor compared:
/// resuming under a changed binary is what `--skip-to` is for. The archive
/// says it was resumed (`execution.resumed_from`), and `corpus bless`
/// refuses any resumed archive rather than trusting a build stamp, which
/// with chained resumes would have to name each record's producer.
pub(crate) fn admit(
    tmp_dir: &std::path::Path,
    skip: SkipTo,
    run: &RunIdentity,
) -> Result<Resume, PipelineError> {
    let pbf = PbfCheckpoint::load(tmp_dir)?;
    if pbf.sort_chunk_compression != run.sort_chunk_compression {
        emit_counter("resume_refusal_sort_compression", 1);
        return Err(PipelineError::resume(
            ResumeRefusal::SortCompressionChanged,
            format!(
                "checkpoint sort chunks use {:?} compression but this run requests {:?}; \
             --compress-sort-chunks must match the setting that wrote the chunks, so \
             --skip-to cannot resume; re-run a full tilegen",
                pbf.sort_chunk_compression, run.sort_chunk_compression
            ),
        ));
    }
    if pbf.input_xxh3_128 != run.input_xxh3_128 {
        emit_counter("resume_refusal_input", 1);
        return Err(PipelineError::resume(
            ResumeRefusal::InputChanged,
            format!(
                "checkpoint was built from a different PBF (chunks: {}, this run: {}); \
             --skip-to would mix two inputs into one archive - re-run a full tilegen",
                pbf.input_xxh3_128, run.input_xxh3_128,
            ),
        ));
    }
    // The chunks encode the producer config: zoom range, fanout caps,
    // simplification. They cannot be reinterpreted under different settings,
    // and reusing them would record settings the tiles were never built under.
    if pbf.producer_config != run.producer_config {
        emit_counter("resume_refusal_producer_config", 1);
        let diffs =
            crate::provenance::producer_config_diff(&pbf.producer_config, &run.producer_config);
        let message = format!(
            "checkpoint chunks were produced under a different config: {}; \
             --skip-to cannot reinterpret them - re-run a full tilegen",
            diffs.join("; "),
        );
        return Err(PipelineError::resume(
            ResumeRefusal::ProducerConfigChanged { fields: diffs },
            message,
        ));
    }
    let completion = match skip {
        SkipTo::Ocean => None,
        SkipTo::Sort | SkipTo::Assemble => {
            let completion = ChunkCompletion::load(tmp_dir)?;
            if completion.ocean != run.ocean {
                emit_counter("resume_refusal_ocean", 1);
                return Err(PipelineError::resume(
                    ResumeRefusal::OceanChanged,
                    "the ocean chunks on disk were produced from a different ocean input than \
                     this run names; --skip-to sort and assemble reuse them, so resume from \
                     --skip-to ocean to rebuild the ocean instead",
                ));
            }
            Some(completion)
        }
    };
    Ok(Resume { pbf, completion })
}

fn write_json<T: Serialize>(path: &std::path::Path, record: &T) -> Result<(), PipelineError> {
    let content = serde_json::to_string(record).map_err(|error| {
        PipelineError::internal(format!("could not serialize {}", path.display())).with_cause(error)
    })?;
    std::fs::write(path, content)
        .map_err(|error| PipelineError::io(format!("could not write {}", path.display()), error))
}

/// Read a resume record. A missing file is the refusal `missing` builds;
/// any other read failure is classed by its own evidence, since a
/// permission or disk error does not show the record is absent. The bytes
/// go to the parser unchanged, so invalid UTF-8 refuses as malformed.
fn read_record(
    path: &std::path::Path,
    missing: impl FnOnce() -> PipelineError,
) -> Result<Vec<u8>, PipelineError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(missing()),
        Err(error) => Err(PipelineError::io(
            format!("could not read {}", path.display()),
            error,
        )),
    }
}

/// Parse a record, refusing any other version before reading its fields:
/// an older layout would otherwise surface as a confusing field error.
/// Bytes that are not UTF-8 fail here, as malformed.
fn parse_versioned<T: serde::de::DeserializeOwned>(content: &[u8]) -> Option<T> {
    let doc: serde_json::Value = serde_json::from_slice(content).ok()?;
    if doc.get("version").and_then(serde_json::Value::as_u64) != Some(u64::from(CHECKPOINT_VERSION))
    {
        return None;
    }
    serde_json::from_value(doc).ok()
}

#[cfg(test)]
mod tests;
