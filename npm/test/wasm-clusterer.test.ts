import { createRequire } from 'node:module';
import { describe, expect, it } from 'vitest';
import { ClustererError, WASM_MAX_ROWS, WasmClusterer } from '../src/index.js';

function blobs(): Float32Array[] {
  let state = 42n;
  const next = () => {
    state = (state * 6364136223846793005n + 1442695040888963407n) & 0xffffffffffffffffn;
    return Number(state >> 33n) / 0xffffffff - 0.5;
  };
  const out: Float32Array[] = [];
  for (let blob = 0; blob < 3; blob++) {
    for (let i = 0; i < 30; i++) {
      const v = new Float32Array(8);
      v[blob * 2] = 10.0;
      for (let j = 0; j < 8; j++) v[j] += next() * 0.5;
      out.push(v);
    }
  }
  return out;
}

const PARAMS = { nComponents: 0, nNeighbors: 15, minClusterSize: 5, seed: 42 };

describe('WasmClusterer', () => {
  it('separates three blobs', async () => {
    const result = await new WasmClusterer().cluster(blobs(), PARAMS);
    expect(new Set(result.assignments.filter((l) => l >= 0)).size).toBe(3);
  });

  it('is deterministic across runs', async () => {
    const c = new WasmClusterer();
    const a = await c.cluster(blobs(), PARAMS);
    const b = await c.cluster(blobs(), PARAMS);
    expect(a.assignments).toEqual(b.assignments);
  });

  it('throws ClustererError on ragged input', async () => {
    const ragged = [new Float32Array(8), new Float32Array(5)];
    await expect(new WasmClusterer().cluster(ragged, PARAMS)).rejects.toThrow(ClustererError);
  });

  it.each([Number.NaN, -1, 1.5, 2 ** 53])('rejects seed %p rather than coercing it', async (seed) => {
    await expect(
      new WasmClusterer().cluster(blobs(), { ...PARAMS, seed })
    ).rejects.toThrow(/seed must be/);
  });

  it.each([
    ['nComponents', -1],
    ['nComponents', 2.7],
    ['nNeighbors', Number.NaN],
    ['minClusterSize', -3]
  ])('rejects %s %p rather than coercing it', async (name, value) => {
    await expect(
      new WasmClusterer().cluster(blobs(), { ...PARAMS, [name]: value })
    ).rejects.toThrow(new RegExp(`${name} must be a non-negative integer`));
  });

  it('rejects zero-dimensional vectors', async () => {
    const empty = Array.from({ length: 6 }, () => new Float32Array(0));
    await expect(new WasmClusterer().cluster(empty, PARAMS)).rejects.toThrow(/zero-dimensional/);
  });

  it('reports nComponents above the input width with the Rust message', async () => {
    await expect(
      new WasmClusterer().cluster(blobs(), { ...PARAMS, nComponents: 9 })
    ).rejects.toThrow(/n_components 9 exceeds the input width 8/);
  });

  it('throws ClustererError above WASM_MAX_ROWS', async () => {
    const many = Array.from({ length: WASM_MAX_ROWS + 1 }, () => new Float32Array(2));
    await expect(new WasmClusterer().cluster(many, PARAMS)).rejects.toThrow(/MAX_ROWS/);
  });

  // Empirically-established boundary (see contracts-report.md fix-round):
  // the `hdbscan` crate clamps any minClusterSize below 2 up to 2, then
  // panics if row count < that effective minimum. Confirmed identical on
  // both nComponents=0 (direct) and nComponents>0 (reduction) paths. On
  // wasm the panic traps as an opaque JS "unreachable" error rather than a
  // descriptive one — this asserts the guard replaces that with a real
  // message instead.
  it('rejects fewer rows than minClusterSize instead of trapping', async () => {
    const tooFew = [new Float32Array(8), new Float32Array(8)]; // 2 rows, minClusterSize 5
    await expect(
      new WasmClusterer().cluster(tooFew, { ...PARAMS, minClusterSize: 5 })
    ).rejects.toThrow(/too few rows/);
  });
});


// The seed tests above go through validateClusterInput, which rejects the
// same seeds in TS before the wasm binding is ever reached — deleting the
// Rust-side guard in wasm.rs would fail nothing. These call the raw binding
// directly so the guard itself is under test. The glue is required eagerly
// here (same createRequire shape as wasm-lazy-load.test.ts); vitest isolates
// test files, so this cannot disturb that suite's lazy-load assertions.
describe('raw wasm binding seed guard', () => {
  const require = createRequire(import.meta.url);
  const { reduce_and_cluster } = require('../wasm/holomap_clusterer.js');

  it.each([-1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, 2 ** 53])('rejects seed %p', (seed) => {
    expect(() => reduce_and_cluster(new Float32Array(8), 2, 0, 2, 2, seed)).toThrow(/seed must be/);
  });
});
