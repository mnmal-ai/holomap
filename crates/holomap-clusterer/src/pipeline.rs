//! Reduce→cluster pipeline.
//!
//! # Crate choices
//!
//! ## HDBSCAN: `hdbscan` 0.12 (serial feature only)
//!
//! Pure-Rust implementation using Prim's MST and single-linkage condensation —
//! zero RNG, fully deterministic given fixed input order.  The "parallel"
//! feature (rayon) is disabled to prevent any thread-scheduling non-determinism
//! from creeping in via parallel MST construction.  Returns `Vec<i32>` with -1
//! for noise; no membership-probability API is exposed by this crate.
//!
//! ## Reduction: `holomap` — seedable deterministic UMAP
//!
//! Replaces the PCA (nalgebra SVD) stage that was the only viable Rust
//! reduction in Phase-0: PCA is a linear transform and cannot preserve the
//! local neighbourhood density of 1024-d cosine-normalised text embeddings.
//!
//! holomap is the project's own seedable UMAP-class Rust crate.
//! A standalone Python gate — which reduces with holomap but clusters with sklearn's
//! HDBSCAN, a different clusterer from the one this crate uses — produced 36
//! clusters / 27.2% noise / 7-8 coherent qualitative samples / byte-identical
//! determinism / 2.46 s — all hard gates green.  That result reopens the
//! GO-Rust path. This crate's own all-Rust pipeline (holomap + the `hdbscan`
//! crate) reproduces 36 clusters / 30.0% noise on the same corpus — see
//! `tests/fixture_regression.rs`.
//!
//! ## Pipeline metric
//!
//! Corpus embeddings are bge-m3 / 1024-d, L2-normalised.  The pipeline
//! preserves the normalisation (see `l2_normalise`) and then passes
//! `Metric::Cosine` to holomap so the kNN stage uses cosine distance — the
//! natural choice for magnitude-normalised text embeddings and matching the
//! Python UMAP baseline (`metric='cosine'`).  On the unit sphere cosine
//! distance is equivalent to squared Euclidean, but the cosine path gives
//! numerically cleaner distances because the dot-product accumulates in f64.
//!
//! ## umap-learn parameter correspondence
//!
//! The Python baseline uses:
//!   `UMAP(n_components=10, n_neighbors=15, min_dist=0.0, metric='cosine')`
//! holomap defaults: n_components=2, n_neighbors=15, min_dist=0.1, metric=Euclidean.
//! We override n_components, n_neighbors, metric, and seed from the protocol params.
//! min_dist is left at holomap's default (0.1) — NOT 0.0 — because the
//! standalone sklearn-HDBSCAN gate (see attribution above) confirmed 0.1
//! passes the hard gates (36/27.2%) while 0.0 regresses (13/45.2%); this
//! crate's own all-Rust pipeline agrees at 36/30.0% (see
//! `tests/fixture_regression.rs`).  holomap's SGD schedule handles the
//! zero-min-dist edge case differently from umap-learn's.  spread (1.0) and
//! n_epochs (auto) match umap-learn's defaults and are left at holomap's
//! defaults.
//!
//! ## Determinism contract
//!
//! `hdbscan` serial: deterministic by algorithm (graph-based MST, no RNG).
//! `holomap`: seeded PCG RNG, seed supplied from the protocol `seed` field.
//! Thread pool: neither crate uses rayon in the paths we call.
//! Result: same input + same seed → byte-identical assignments, always.

use crate::protocol::{Request, Response, PROTOCOL_VERSION};
use hdbscan::{DistanceMetric, Hdbscan, HdbscanHyperParams};
use holomap::{Holomap, Metric};

/// Run the reduce→cluster pipeline: L2-normalise → optional holomap
/// reduction → HDBSCAN.
///
/// Never panics and never aborts on bad input. Every failure — an unsupported
/// protocol version, empty input, ragged or zero-width vectors, fewer rows
/// than `max(min_cluster_size, 2)`, `n_components` above the input width, a
/// reduction or clustering error — comes back as a [`Response`] with `error` set and
/// `assignments` empty. That is deliberate: the binary wrapping this is a
/// long-lived per-line server, and one malformed request must not take down
/// the batch behind it.
///
/// Note it L2-normalises internally as step 1, so pre-normalising the input
/// is mathematically redundant. It is not behaviourally redundant — see the
/// stability note in the module docs before assuming the two are equivalent.
pub fn run_pipeline(req: &Request) -> Response {
    if req.protocol_version != PROTOCOL_VERSION {
        return error_response(format!(
            "unsupported protocol_version {}",
            req.protocol_version
        ));
    }
    if req.vectors.is_empty() {
        return error_response("empty input".to_string());
    }
    let dims: Vec<usize> = req.vectors.iter().map(|v| v.len()).collect();
    if dims.windows(2).any(|w| w[0] != w[1]) {
        return error_response("vector dimensions inconsistent".to_string());
    }
    let dim = dims[0];
    if dim == 0 {
        return error_response("zero-dimensional vectors".to_string());
    }
    // Holomap's own reduction rejects non-finite input up front, but the
    // n_components == 0 path feeds vectors straight to HDBSCAN, which
    // panics on a NaN ("Invalid float", hdbscan-0.12 core_distances/serial.rs).
    // A panic here breaks the per-line server contract (wasm turns it into an
    // opaque trap; the subprocess dies with exit 101), so reject in band like
    // every other failure.
    if let Some((row, col)) = req
        .vectors
        .iter()
        .enumerate()
        .find_map(|(i, v)| v.iter().position(|x| !x.is_finite()).map(|j| (i, j)))
    {
        return error_response(format!(
            "input contains a non-finite value at row {row}, column {col}"
        ));
    }

    // hdbscan clamps min_cluster_size below 2 up to 2 (announcing it with a
    // println! that would corrupt the JSON-lines stdout), then indexes out of
    // bounds when there are fewer rows than that. Clamp here so it never
    // prints, and reject the short input in band.
    let min_cluster_size = req.params.min_cluster_size.max(2);
    if req.vectors.len() < min_cluster_size {
        return error_response(format!(
            "too few rows: got {}, need at least {min_cluster_size} for min_cluster_size {}",
            req.vectors.len(),
            req.params.min_cluster_size
        ));
    }
    // holomap allocates rows * n_components up front, so an oversized value
    // aborts the process on allocation failure instead of returning an error.
    if req.params.n_components > dim {
        return error_response(format!(
            "n_components {} exceeds the input width {dim}",
            req.params.n_components
        ));
    }
    // The norm is accumulated in f32 (changing that would move results, see
    // the stability note), so large finite values overflow it to infinity and
    // the row would silently normalise to all zeros. Tiny non-zero values
    // underflow it to 0 instead, and the row would be passed through
    // un-normalised as if it were a zero vector. A true zero row is allowed.
    for (row, v) in req.vectors.iter().enumerate() {
        let sq: f32 = v.iter().map(|x| x * x).sum();
        let problem = if sq.is_infinite() {
            "large to normalise: its squared norm overflows f32"
        } else if sq == 0.0 && v.iter().any(|&x| x != 0.0) {
            "small to normalise: its squared norm underflows f32"
        } else {
            continue;
        };
        return error_response(format!("row {row} is too {problem}"));
    }

    // Step 1 — L2-normalise. hdbscan's API takes &[Vec<T>], so the two
    // paths differ in representation:
    // - no reduction (n_components == 0): normalise straight into rows —
    //   one copy, no flat+rows duplication.
    // - reduction: normalise into one flat buffer, feed it to holomap
    //   (flat) directly, and chunk back into rows only at the hdbscan
    //   boundary. This saves one full copy of the input on that path.
    // Zero vectors are left as-is (all-zeros).
    let to_cluster: Vec<Vec<f32>> = if req.params.n_components == 0 {
        l2_normalise(&req.vectors)
    } else {
        let normed = l2_normalise_flat(&req.vectors, dim);
        match holomap_reduce(
            &normed,
            dim,
            req.params.n_components,
            req.params.n_neighbors,
            req.params.seed,
        ) {
            Ok(embedding) => {
                drop(normed);
                embedding
                    .chunks_exact(req.params.n_components)
                    .map(<[f32]>::to_vec)
                    .collect()
            }
            Err(e) => return error_response(format!("holomap reduction failed: {e}")),
        }
    };

    // Step 2 — HDBSCAN (serial, no rayon, fully deterministic).
    // min_samples is intentionally NOT set — the `hdbscan` crate defaults it to
    // min_cluster_size, which matches sklearn's `HDBSCAN(min_cluster_size=5)`
    // default (min_samples=None → min_cluster_size).  Setting it to n_neighbors
    // (15) degrades cluster count drastically (8 vs 36 on the reference corpus).
    // The same default applies on the n_components == 0 direct path.
    let hp = HdbscanHyperParams::builder()
        .min_cluster_size(min_cluster_size)
        .dist_metric(DistanceMetric::Euclidean)
        .build();

    let clusterer = Hdbscan::new(&to_cluster, hp);
    match clusterer.cluster() {
        Ok(labels) => Response {
            protocol_version: PROTOCOL_VERSION,
            assignments: labels,
            // The `hdbscan` crate (0.12) does not expose membership
            // probabilities — only the label vec is returned by .cluster().
            probabilities: None,
            error: None,
        },
        Err(e) => error_response(format!("HDBSCAN failed: {e:?}")),
    }
}

/// L2-normalise every vector → `Vec<Vec<f32>>` (per-row). Zero vectors are
/// left as-is (all-zeros). Nothing makes them noise: they are labelled like
/// any other row, and enough of them form a cluster of their own.
fn l2_normalise(vecs: &[Vec<f32>]) -> Vec<Vec<f32>> {
    vecs.iter()
        .map(|v| {
            let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm == 0.0 {
                v.clone()
            } else {
                v.iter().map(|x| x / norm).collect()
            }
        })
        .collect()
}

/// L2-normalise every vector into a single flat row-major buffer (`n * dim`).
/// Zero vectors are left as-is (all-zeros).
fn l2_normalise_flat(vecs: &[Vec<f32>], dim: usize) -> Vec<f32> {
    let mut flat = Vec::with_capacity(vecs.len() * dim);
    for v in vecs {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm == 0.0 {
            flat.extend_from_slice(v);
        } else {
            flat.extend(v.iter().map(|x| x / norm));
        }
    }
    flat
}

/// Reduce via holomap (seedable UMAP-class).
///
/// Parameter choices:
/// - metric = Cosine: corpus embeddings are bge-m3 / L2-normalised; cosine is
///   the natural distance for text embeddings and matches the Python baseline.
/// - min_dist = 0.1 (holomap default): the standalone gate
///   (holomap reduction + sklearn's HDBSCAN, not this crate's clusterer)
///   confirmed that min_dist=0.1 produces 36 clusters / 27.2% noise (all
///   hard gates green). This crate's own all-Rust pipeline (holomap +
///   the `hdbscan` crate) reproduces 36 clusters / 30.0% noise at the same
///   setting — see `tests/fixture_regression.rs`. Setting min_dist=0.0 to
///   match the Python baseline's umap-learn call degrades to 13 / 45.2%
///   — holomap's SGD schedule and the Python umap-learn schedule differ in
///   how they handle the zero-min-dist edge case, so the holomap default is
///   the correct setting here (not 0.0).
/// - spread = 1.0 (holomap default): matches umap-learn default.
/// - n_epochs = None (holomap auto: 500 ≤ 10k pts, 200 above): matches the
///   auto-epoch logic in umap-learn's reference implementation.
/// - n_components, n_neighbors, seed: from the protocol params.
///
/// Output is the flat embedding (n_samples * n_components).
fn holomap_reduce(
    flat: &[f32],
    n_features: usize,
    n_components: usize,
    n_neighbors: usize,
    seed: u64,
) -> Result<Vec<f32>, Box<dyn std::error::Error>> {
    let embedding = Holomap::builder(seed)
        .n_components(n_components)
        .n_neighbors(n_neighbors)
        .metric(Metric::Cosine)
        // min_dist: 0.1 (holomap default) — NOT 0.0.
        // See doc comment above for the full rationale.
        // spread defaults to 1.0, n_epochs defaults to auto — no overrides needed.
        .fit_transform(flat, n_features)?;

    Ok(embedding)
}

fn error_response(msg: String) -> Response {
    Response {
        protocol_version: PROTOCOL_VERSION,
        assignments: vec![],
        probabilities: None,
        error: Some(msg),
    }
}
