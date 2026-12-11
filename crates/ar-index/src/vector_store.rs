//! Repository-scoped storage and similarity search for symbol embeddings.

use crate::embed::EmbeddedSymbol;
use crate::repo_scope::RepoScope;
use async_trait::async_trait;
use core::cmp::Ordering;
use std::collections::HashMap;
use tokio::sync::Mutex;

#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "re-exported at the crate root as ar_index::VectorStoreError, where the module name \
              does not appear; ar-review imports it under that name"
)]
pub enum VectorStoreError {
    #[error("storage error: {0}")]
    Storage(String),
}

#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Look up symbols in `scope` whose `(path, name, line_start)` matches
    /// one of `keys`. The returned map is keyed by the same tuple. Callers
    /// reuse embeddings when the stored content matches the current snippet.
    async fn fetch_by_keys(
        &self,
        keys: &[(String, String, u32)],
        scope: &RepoScope,
    ) -> Result<HashMap<(String, String, u32), EmbeddedSymbol>, VectorStoreError>;

    /// Return the `top_k` symbols in `scope` whose embeddings are most
    /// similar to `query`, descending by similarity score (1.0 = identical
    /// direction, 0.0 = orthogonal, -1.0 = opposite).
    async fn query_nearest(
        &self,
        query: &[f32],
        top_k: usize,
        scope: &RepoScope,
    ) -> Result<Vec<ScoredSymbol>, VectorStoreError>;

    /// Insert pre-embedded symbols into `scope`. A matching symbol
    /// (same path + name + `line_start`) is replaced within that scope.
    async fn upsert(
        &self,
        symbols: &[EmbeddedSymbol],
        scope: &RepoScope,
    ) -> Result<(), VectorStoreError>;
}

/// A stored symbol with its similarity to a query embedding.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "ar-review (context_builder, rag_context) builds ScoredSymbol with a struct \
              literal; #[non_exhaustive] would break that construction"
)]
pub struct ScoredSymbol {
    /// Cosine similarity between the query and `symbol.embedding`.
    pub score: f32,
    /// The matched symbol, including its stored embedding.
    pub symbol: EmbeddedSymbol,
}

/// In-memory vector store with cosine similarity search over one
/// repository's symbols per query.
#[expect(
    clippy::module_name_repetitions,
    reason = "re-exported at the crate root as ar_index::InMemoryVectorStore, where the module \
              name does not appear; ar-gateway and ar-review use it under that name"
)]
pub struct InMemoryVectorStore {
    /// Symbols grouped by repository, with unique `(path, name, line_start)` keys in each.
    inner: Mutex<HashMap<RepoScope, Vec<EmbeddedSymbol>>>,
}

impl Default for InMemoryVectorStore {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryVectorStore {
    /// Whether the store holds no symbols.
    #[inline]
    pub async fn is_empty(&self) -> bool {
        self.inner.lock().await.is_empty()
    }

    /// Number of stored symbols across all repositories.
    #[inline]
    pub async fn len(&self) -> usize {
        self.inner.lock().await.values().map(Vec::len).sum()
    }

    /// An empty store.
    #[inline]
    #[must_use = "building a store has no side effects; the store is the only result"]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl VectorStore for InMemoryVectorStore {
    #[inline]
    async fn fetch_by_keys(
        &self,
        keys: &[(String, String, u32)],
        scope: &RepoScope,
    ) -> Result<HashMap<(String, String, u32), EmbeddedSymbol>, VectorStoreError> {
        let guard = self.inner.lock().await;
        let Some(symbols) = guard.get(scope) else {
            return Ok(HashMap::new());
        };
        let mut out = HashMap::with_capacity(keys.len());
        for sym in symbols {
            let key = symbol_key(sym);
            if keys.contains(&key) {
                out.insert(key, sym.clone());
            }
        }
        Ok(out)
    }

    #[inline]
    async fn query_nearest(
        &self,
        query: &[f32],
        top_k: usize,
        scope: &RepoScope,
    ) -> Result<Vec<ScoredSymbol>, VectorStoreError> {
        let guard = self.inner.lock().await;
        let Some(symbols) = guard.get(scope) else {
            return Ok(Vec::new());
        };
        let mut scored: Vec<ScoredSymbol> = symbols
            .iter()
            .map(|stored| ScoredSymbol {
                symbol: stored.clone(),
                score: cosine_similarity(query, &stored.embedding),
            })
            .collect();
        scored.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(Ordering::Equal)
        });
        scored.truncate(top_k);
        Ok(scored)
    }

    #[inline]
    async fn upsert(
        &self,
        symbols: &[EmbeddedSymbol],
        scope: &RepoScope,
    ) -> Result<(), VectorStoreError> {
        if symbols.is_empty() {
            return Ok(());
        }
        let mut guard = self.inner.lock().await;
        let stored_symbols = guard.entry(scope.clone()).or_default();
        for sym in symbols {
            let key = symbol_key(sym);
            if let Some(existing) = stored_symbols
                .iter_mut()
                .find(|stored| symbol_key(stored) == key)
            {
                *existing = sym.clone();
            } else {
                stored_symbols.push(sym.clone());
            }
        }
        Ok(())
    }
}

/// Identity of a stored symbol: `(path, name, line_start)`.
fn symbol_key(symbol: &EmbeddedSymbol) -> (String, String, u32) {
    (
        symbol.indexed.path.clone(),
        symbol.indexed.symbol.name.clone(),
        symbol.indexed.symbol.line_start,
    )
}

/// Cosine similarity of two equal-length vectors; 0.0 when the lengths
/// differ, either is empty, or either has zero magnitude.
#[expect(
    clippy::float_arithmetic,
    reason = "cosine similarity over f32 embeddings is inherently float arithmetic"
)]
fn cosine_similarity(left: &[f32], right: &[f32]) -> f32 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let dot: f32 = left.iter().zip(right.iter()).map(|(x, y)| x * y).sum();
    let norm_a = left.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b = right.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite_vector_store::SqliteVectorStore;
    use crate::symbols::{Symbol, SymbolKind};
    use crate::walker::IndexedSymbol;
    use core::slice;

    fn scope() -> RepoScope {
        RepoScope::new("acme", "example")
    }

    fn esym(path: &str, name: &str, line_start: u32, embedding: Vec<f32>) -> EmbeddedSymbol {
        EmbeddedSymbol {
            indexed: IndexedSymbol {
                path: path.into(),
                symbol: Symbol {
                    kind: SymbolKind::Function,
                    name: name.into(),
                    line_start,
                    line_end: line_start,
                },
            },
            content: String::new(),
            embedding,
        }
    }

    #[tokio::test]
    async fn memory_vector_store_isolates_repositories() {
        assert_repository_isolation(&InMemoryVectorStore::new()).await;
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "test fixtures report setup failures directly"
    )]
    async fn sqlite_vector_store_isolates_repositories() {
        let store = SqliteVectorStore::in_memory().await.expect("open store");
        assert_repository_isolation(&store).await;
    }

    #[expect(
        clippy::expect_used,
        reason = "test fixtures report setup failures directly"
    )]
    async fn assert_repository_isolation(store: &dyn VectorStore) {
        let alpha = RepoScope::new("acme", "alpha");
        let bravo = RepoScope::new("acme", "bravo");
        let absent = RepoScope::new("acme", "absent");
        let mut alpha_main = esym("src/lib.rs", "main", 1, vec![0.0, 1.0]);
        alpha_main.content = "alpha".into();
        let mut bravo_main = esym("src/lib.rs", "main", 1, vec![1.0, 0.0]);
        bravo_main.content = "bravo".into();
        let bravo_only = esym("src/extra.rs", "extra", 1, vec![1.0, 0.0]);
        store
            .upsert(slice::from_ref(&alpha_main), &alpha)
            .await
            .expect("write alpha");
        store
            .upsert(&[bravo_main.clone(), bravo_only.clone()], &bravo)
            .await
            .expect("write bravo");
        alpha_main.content = "updated alpha".into();
        store
            .upsert(slice::from_ref(&alpha_main), &alpha)
            .await
            .expect("replace alpha");

        let shared_key = symbol_key(&alpha_main);
        let other_key = symbol_key(&bravo_only);
        // Put Bravo's extra key late in the first SQLite chunk and the shared
        // key in the second. Both must honor the scope filter.
        let mut keys: Vec<_> = (0..199)
            .map(|line| ("missing.rs".into(), "missing".into(), line))
            .collect();
        keys.extend([other_key.clone(), shared_key.clone()]);
        let alpha_rows = store
            .fetch_by_keys(&keys, &alpha)
            .await
            .expect("fetch alpha");
        assert_eq!(
            alpha_rows,
            HashMap::from([(shared_key.clone(), alpha_main.clone())])
        );
        let bravo_rows = store
            .fetch_by_keys(&keys, &bravo)
            .await
            .expect("fetch bravo");
        assert_eq!(
            bravo_rows,
            HashMap::from([(shared_key, bravo_main), (other_key, bravo_only)])
        );
        assert!(store
            .fetch_by_keys(&keys, &absent)
            .await
            .expect("fetch absent")
            .is_empty());

        // Bravo has the more similar vectors, but must not enter Alpha's ranking.
        let nearest = store
            .query_nearest(&[1.0, 0.0], 1, &alpha)
            .await
            .expect("query alpha");
        assert_eq!(nearest.len(), 1);
        assert_eq!(nearest.first().expect("alpha result").symbol, alpha_main);
        let no_matches: [ScoredSymbol; 0] = [];
        assert_eq!(
            store
                .query_nearest(&[1.0, 0.0], 10, &absent)
                .await
                .expect("query absent"),
            no_matches
        );
    }

    #[tokio::test]
    #[expect(
        clippy::assert_is_empty,
        reason = "the emptiness assertion stays as written; this lint-only change leaves assertions unedited"
    )]
    #[expect(
        clippy::min_ident_chars,
        reason = "short bindings such as `r`, `s`, `a` and `b` are read by this test's assertions; renaming them would edit those assertions"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "a failed store, lock or setup call should fail this test at that line; unwrap reports the error"
    )]
    async fn empty_store_returns_no_matches() {
        let store = InMemoryVectorStore::new();
        let r = store.query_nearest(&[1.0, 0.0], 5, &scope()).await.unwrap();
        assert!(r.is_empty());
        assert!(store.is_empty().await);
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    #[expect(
        clippy::min_ident_chars,
        reason = "short bindings such as `r`, `s`, `a` and `b` are read by this test's assertions; renaming them would edit those assertions"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "a failed store, lock or setup call should fail this test at that line; unwrap reports the error"
    )]
    async fn upsert_then_query_returns_ranked_results() {
        let store = InMemoryVectorStore::new();
        let east = esym("a.rs", "east", 1, vec![1.0, 0.0]);
        let north_east = esym("a.rs", "ne", 2, vec![1.0, 1.0]);
        let north = esym("a.rs", "north", 3, vec![0.0, 1.0]);
        let west = esym("a.rs", "west", 4, vec![-1.0, 0.0]);
        store
            .upsert(
                &[
                    east.clone(),
                    north_east.clone(),
                    north.clone(),
                    west.clone(),
                ],
                &scope(),
            )
            .await
            .unwrap();
        assert_eq!(store.len().await, 4);

        let r = store.query_nearest(&[1.0, 0.0], 3, &scope()).await.unwrap();
        assert_eq!(r.len(), 3);
        // Closest: east (cos=1.0), then north_east (cos≈0.707), then
        // north (cos=0.0).
        assert_eq!(r[0].symbol.indexed.symbol.name, "east");
        assert!(r[0].score > 0.99);
        assert_eq!(r[1].symbol.indexed.symbol.name, "ne");
        assert!(r[1].score > 0.7 && r[1].score < 0.71);
        assert_eq!(r[2].symbol.indexed.symbol.name, "north");
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    #[expect(
        clippy::min_ident_chars,
        reason = "short bindings such as `r`, `s`, `a` and `b` are read by this test's assertions; renaming them would edit those assertions"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "a failed store, lock or setup call should fail this test at that line; unwrap reports the error"
    )]
    async fn upsert_replaces_on_same_key() {
        let store = InMemoryVectorStore::new();
        let v1 = esym("a.rs", "x", 1, vec![1.0, 0.0]);
        store.upsert(&[v1], &scope()).await.unwrap();
        let v2 = esym("a.rs", "x", 1, vec![0.0, 1.0]);
        store.upsert(slice::from_ref(&v2), &scope()).await.unwrap();
        assert_eq!(store.len().await, 1);
        let r = store.query_nearest(&[0.0, 1.0], 1, &scope()).await.unwrap();
        assert!(r[0].score > 0.99);
        assert_eq!(r[0].symbol.embedding, vec![0.0, 1.0]);
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    #[expect(
        clippy::min_ident_chars,
        reason = "short bindings such as `r`, `s`, `a` and `b` are read by this test's assertions; renaming them would edit those assertions"
    )]
    #[expect(
        clippy::shadow_unrelated,
        reason = "`r` is rebound to each query result in turn and read by the assertions after it; renaming would edit those assertions"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "a failed store, lock or setup call should fail this test at that line; unwrap reports the error"
    )]
    async fn cosine_handles_zero_vectors_and_mismatched_lengths() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(&[esym("a.rs", "zero", 1, vec![0.0, 0.0])], &scope())
            .await
            .unwrap();
        let r = store.query_nearest(&[1.0, 0.0], 1, &scope()).await.unwrap();
        assert_eq!(r[0].score, 0.0);
        // Mismatched length → 0.0
        let r = store.query_nearest(&[1.0], 1, &scope()).await.unwrap();
        assert_eq!(r[0].score, 0.0);
    }

    #[tokio::test]
    #[expect(
        clippy::get_unwrap,
        reason = "indexes results whose length this test sets up or asserts; an out-of-range index fails the test, as it should"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "a failed store, lock or setup call should fail this test at that line; unwrap reports the error"
    )]
    async fn in_memory_fetch_by_keys_returns_only_matches() {
        let store = InMemoryVectorStore::new();
        store
            .upsert(
                &[
                    esym("a.rs", "foo", 1, vec![1.0]),
                    esym("a.rs", "bar", 5, vec![0.5]),
                ],
                &scope(),
            )
            .await
            .unwrap();
        let got = store
            .fetch_by_keys(
                &[
                    ("a.rs".into(), "foo".into(), 1),
                    ("a.rs".into(), "missing".into(), 9),
                ],
                &scope(),
            )
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        let key: (String, String, u32) = ("a.rs".to_owned(), "foo".to_owned(), 1);
        assert_eq!(got.get(&key).unwrap().embedding, vec![1.0]);
    }

    #[tokio::test]
    #[expect(
        clippy::as_conversions,
        clippy::cast_sign_loss,
        reason = "test fixture values (small loop indices, ids and byte lengths) are far inside the target type's range, so the cast is exact"
    )]
    #[expect(
        clippy::default_numeric_fallback,
        reason = "the loop bounds are small literals that take the default integer type; the fixture casts each index explicitly where it needs u32"
    )]
    #[expect(
        clippy::min_ident_chars,
        reason = "short bindings such as `r`, `s`, `a` and `b` are read by this test's assertions; renaming them would edit those assertions"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "a failed store, lock or setup call should fail this test at that line; unwrap reports the error"
    )]
    async fn top_k_caps_results() {
        let store = InMemoryVectorStore::new();
        for i in 0..10 {
            store
                .upsert(
                    &[esym("a.rs", &format!("s{i}"), i as u32 + 1, vec![1.0, 0.0])],
                    &scope(),
                )
                .await
                .unwrap();
        }
        let r = store.query_nearest(&[1.0, 0.0], 3, &scope()).await.unwrap();
        assert_eq!(r.len(), 3);
    }
}
