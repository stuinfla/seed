# ADR-046: Vector Store API v2 — Advanced Query, Compaction, and Graph Inspection

| Field | Value |
|-------|-------|
| **Status** | Accepted (Rev 2) |
| **Date** | 2026-02-23 |
| **Rev 2** | 2026-02-23 — Deployed to Pi, all 9 endpoints validated with 42,705 vectors |
| **Authors** | ruv, claude-flow |
| **Depends on** | ADR-038 (Cognitum Seed Appliance), ADR-039 (kNN graph) |

## Context

The cognitum-agent exposes a Vector Store API via `POST /store/query`, `POST /store/ingest`, and `POST /store/delete`. A gap analysis against the core ruvector library reveals **9 capabilities that exist internally but lack API exposure**, plus fundamental query features that modern vector stores require.

### Current API (Before)

| Method | Path | What it does |
|--------|------|--------------|
| GET | /store/status | Store stats |
| POST | /store/ingest | Batch ingest vectors |
| POST | /store/query | k-NN cosine search (no filters, no metric choice) |
| POST | /store/delete | Soft-delete by IDs |
| GET | /store/sync | Pull all live vectors |
| POST | /store/sync | Push (alias of ingest) |

Missing: get-by-ID, manual compact, filtered search, metadata update, deleted IDs, distance metric selection, content-hash dedup, kNN graph stats, batch delete.

## Decision

Add **9 new endpoints** to the Vector Store API. All are backwards-compatible additions — no existing endpoint behavior changes.

### New Endpoints

| # | Method | Path | Auth | Description |
|---|--------|------|------|-------------|
| 1 | GET | `/store/vectors/{id}` | No | Get single vector + metadata by ID |
| 2 | POST | `/store/compact` | Yes | Manual compaction trigger |
| 3 | POST | `/store/query` (extended) | No | Add `metric` and `filter` fields |
| 4 | PUT | `/store/vectors/{id}/metadata` | Yes | Update metadata without re-ingest |
| 5 | GET | `/store/deleted` | No | List tombstoned vector IDs |
| 6 | POST | `/store/ingest` (extended) | Yes | Add `dedup: true` for content-hash mode |
| 7 | GET | `/store/graph/stats` | No | kNN graph summary (nodes, edges, density) |
| 8 | GET | `/store/graph/neighbors/{id}` | No | kNN neighbors of a specific vector |
| 9 | DELETE | `/store/vectors` | Yes | Batch delete (alternative to POST /store/delete) |

### Endpoint Details

#### 1. GET /store/vectors/{id}

Returns a single vector with its data and metadata. O(1) via HashMap index lookup.

**Response:**
```json
{
  "id": 42,
  "vector": [0.1, 0.2, ...],
  "metadata": [{"field_id": 0, "value": {"String": "label"}}],
  "slot": 7,
  "deleted": false
}
```

Returns 404 if ID not found. Includes `deleted: true` if soft-deleted but not yet compacted.

#### 2. POST /store/compact

Triggers immediate compaction. Requires pairing (AUTH). Runs synchronously (small stores <50k) — returns compaction result.

**Response:**
```json
{
  "reclaimed_bytes": 4096,
  "vectors_compacted": 2000,
  "epoch": 5001,
  "witness_head": "abc123..."
}
```

#### 3. Extended POST /store/query

Two new optional fields:

- `metric`: `"cosine"` (default), `"l2"`, or `"dot"` — distance metric selection
- `filter`: metadata predicate array for pre-filtering

```json
{
  "vector": [0.1, 0.2, ...],
  "k": 10,
  "metric": "l2",
  "filter": [{"field_id": 0, "op": "eq", "value": {"String": "category-a"}}]
}
```

**Filter operators:** `eq`, `neq`, `gt`, `lt`, `gte`, `lte` (numeric), `contains` (string substring).

Filters are applied during the scan (post-filter), not as a pre-filter index. This is O(n) regardless but avoids a secondary index on the 512MB Pi.

#### 4. PUT /store/vectors/{id}/metadata

Update metadata for an existing vector without re-ingesting the vector data. Writes a ENTRY_META_ONLY record to the RVF file.

```json
{
  "metadata": [{"field_id": 1, "value": {"String": "updated-label"}}]
}
```

The store already supports `ENTRY_META_ONLY` (0x03) in the file format; we just need to expose a write path.

#### 5. GET /store/deleted

Returns the set of deleted (tombstoned) vector IDs. Useful for sync clients to know what was removed.

```json
{
  "deleted_ids": [42, 99, 1337],
  "count": 3,
  "epoch": 5000
}
```

#### 6. Extended POST /store/ingest — dedup mode

New optional field `dedup: true`. When set, uses `store_pattern_content_hash()` instead of `store_pattern()`. Same content → same ID → no duplicate storage.

```json
{
  "vectors": [[0, [0.1, 0.2, ...]]],
  "dedup": true
}
```

When `dedup: true`, the `id` field in each vector tuple is ignored — the content-hash becomes the ID.

#### 7. GET /store/graph/stats

Returns kNN graph health metrics:

```json
{
  "nodes": 20000,
  "total_edges": 280000,
  "avg_degree": 14.0,
  "orphan_count": 12,
  "dirty_count": 5,
  "pending_inserts": 3,
  "mean_max_sim": 0.82,
  "core_count": 19500,
  "boundary_count": 488
}
```

#### 8. GET /store/graph/neighbors/{id}

Returns the k=16 nearest neighbors of a specific vector from the kNN graph:

```json
{
  "id": 42,
  "slot": 7,
  "neighbors": [
    {"id": 55, "slot": 12, "similarity": 0.95},
    {"id": 23, "slot": 3, "similarity": 0.87}
  ],
  "degree": 14
}
```

#### 9. DELETE /store/vectors (batch)

Alternative to POST /store/delete for REST purity. Same behavior.

## Implementation

### Files Modified

| File | Changes |
|------|---------|
| `api.rs` | 9 new route matches in dispatch(), 9 new handler functions, INDEX_HTML updates |
| `rvf_bridge.rs` | `get_vector()`, `get_metadata()`, `update_metadata()`, `deleted_ids()`, `query_with_metric()`, `query_filtered()`, `graph_stats()` methods |

### rvf_bridge.rs New Methods

```rust
// O(1) lookup by ID
pub fn get_vector(&self, id: u64) -> Option<(Vec<f32>, Vec<MetadataEntry>, bool)>

// Metadata-only update (appends ENTRY_META_ONLY to file)
pub fn update_metadata(&mut self, id: u64, meta: Vec<MetadataEntry>) -> Result<(), String>

// Deleted ID set
pub fn deleted_ids(&self) -> &HashSet<u64>

// Query with metric choice
pub fn query_with_metric(&self, vector: &[f32], k: usize, metric: &str,
    filter: Option<&[MetadataFilter]>) -> Result<Vec<SearchResult>, String>

// Graph statistics
pub fn graph_stats(&self) -> GraphStats
```

### Performance Budget

All new operations must fit within the Pi Zero 2 W constraints:

| Operation | Target | Notes |
|-----------|--------|-------|
| GET /store/vectors/{id} | < 1ms | O(1) HashMap lookup |
| POST /store/compact | < 5s for 20k vectors | Already benchmarked at ~3s |
| Filtered query (20k, k=10) | < 150ms | Full scan + filter eval |
| L2/dot metric query | Same as cosine | Different distance formula, same scan |
| GET /store/graph/stats | < 5ms | Single-pass kNN scan |
| Metadata update | < 1ms | Single file append |

### Backwards Compatibility

- No existing endpoint behavior changes
- `POST /store/query` without `metric`/`filter` fields behaves identically to before
- `POST /store/ingest` without `dedup` field behaves identically to before

## Test Plan

1. Unit tests for each new `rvf_bridge` method (~20 tests)
2. Endpoint integration tests for all 9 routes (~20 tests)
3. All existing 343 tests pass unchanged
4. Build on Windows (virtual mode) + cross-compile ARM
5. Deploy to Pi, validate all endpoints via `test-endpoints.sh`
6. Benchmark: filtered query, L2 query, compact, graph stats

## Consequences

- **Positive**: Full-featured vector store API; clients can do point lookups, filtered search, metric selection, graph inspection — no more workarounds
- **Positive**: Content-hash dedup eliminates duplicate vectors from bulk imports
- **Negative**: ~200 lines added to api.rs, ~150 lines to rvf_bridge.rs — still well within the 500-line module guideline
- **Risk**: Filtered search is O(n) scan — acceptable at 20k vectors but may need indexing if stores grow to 100k+
