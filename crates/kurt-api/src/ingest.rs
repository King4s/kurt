// Port of deployed api/knowledge/ingest.js — documentForContent + ingestDocument.
// The DB writes (documents upsert + chunks with to_tsvector('simple', ...)) match
// the Node SQL so the searchable index is identical; the only addition is the
// embedding column (Fase 2+, Node never had embeddings), carried over by
// chunk_hash for unchanged chunks so re-ingest does not re-embed them.

use crate::chunker::{chunk_markdown, detect_category, detect_language, extract_tags};
use sha1::{Digest, Sha1};
use sqlx::PgPool;

pub struct Document {
    #[allow(dead_code)]
    pub source_path: String,
    pub content: String,
    pub content_hash: String,
    pub title: String,
    pub category: String,
    pub language: String,
    pub tags: Vec<String>,
    pub char_count: i64,
}

fn sha1_hex(s: &str) -> String {
    let mut h = Sha1::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// documentForContent(sourcePath, content). Returns None when content is blank.
pub fn document_for_content(source_path: &str, content: &str) -> Option<Document> {
    let normalized_source_path = source_path.replace('\\', "/");
    let normalized_content = content.to_string();
    if normalized_content.trim().is_empty() {
        return None;
    }
    // char_count = content.length (JS string length = UTF-16 code units). For the
    // ASCII/BMP markdown Kurt stores this equals char count; we use chars().count()
    // which matches for the BMP and keeps the value stable.
    let char_count = normalized_content.chars().count() as i64;
    Some(Document {
        content_hash: sha1_hex(&format!("{normalized_source_path}|{normalized_content}")),
        title: basename(&normalized_source_path),
        category: detect_category(&normalized_source_path).to_string(),
        language: detect_language(&normalized_content).to_string(),
        tags: extract_tags(&normalized_source_path, &normalized_content),
        char_count,
        source_path: normalized_source_path,
        content: normalized_content,
    })
}

pub struct IngestResult {
    pub indexed: i64,
    #[allow(dead_code)]
    pub source_path: String,
}

/// ingestDocument(pool, document) — single-doc transactional ingest, returns the
/// number of indexed chunks. Errors mirror Node ("no indexable chunks").
pub async fn ingest_document(pool: &PgPool, doc: &Document) -> Result<IngestResult, String> {
    let chunks = chunk_markdown(&doc.content);
    if chunks.is_empty() {
        return Err("document has no indexable Markdown chunks".into());
    }

    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;

    // Upsert the document row (ON CONFLICT (source_path)).
    let row: (i64,) = sqlx::query_as(
        r#"INSERT INTO agent_knowledge.documents
             (source_path, title, category, language, tags, content_hash, char_count, updated_at)
           VALUES ($1,$2,$3,$4,$5::jsonb,$6,$7,NOW())
           ON CONFLICT (source_path)
           DO UPDATE SET title=EXCLUDED.title, category=EXCLUDED.category,
             language=EXCLUDED.language, tags=EXCLUDED.tags::jsonb,
             content_hash=EXCLUDED.content_hash, char_count=EXCLUDED.char_count, updated_at=NOW()
           RETURNING id"#,
    )
    .bind(&doc.source_path)
    .bind(&doc.title)
    .bind(&doc.category)
    .bind(&doc.language)
    .bind(serde_json::to_string(&doc.tags).unwrap_or_else(|_| "[]".into()))
    .bind(&doc.content_hash)
    .bind(doc.char_count)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let doc_id = row.0;

    // Embedding reuse: chunk_hash covers source_path|heading_path|index|text,
    // so an unchanged chunk (append-only files like the facts journal, minor
    // edits elsewhere) keeps its embedding instead of being re-embedded on
    // every re-ingest. Fetched BEFORE the delete below.
    let existing_embs: std::collections::HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT chunk_hash, embedding::text FROM agent_knowledge.chunks
         WHERE doc_id=$1 AND embedding IS NOT NULL",
    )
    .bind(doc_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();

    // Replacing a document removes chunks that no longer exist.
    sqlx::query("DELETE FROM agent_knowledge.chunks WHERE doc_id=$1")
        .bind(doc_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

    let mut indexed: i64 = 0;
    // (chunk id, chunk text) for chunks that still need an embedding.
    let mut pending_embed: Vec<(i64, String)> = Vec::new();
    for c in &chunks {
        let chunk_hash = sha1_hex(&format!(
            "{}|{}|{}|{}",
            doc.source_path, c.heading_path, c.chunk_index, c.chunk_text
        ));
        let char_count = c.chunk_text.chars().count() as i64;
        let reused = existing_embs.get(&chunk_hash);
        let row: (i64,) = sqlx::query_as(
            r#"INSERT INTO agent_knowledge.chunks
                 (doc_id, chunk_index, heading_path, chunk_text, chunk_hash, tsv, char_count, embedding)
               VALUES ($1,$2,$3,$4,$5, to_tsvector('simple',$4), $6, $7::vector)
               RETURNING id"#,
        )
        .bind(doc_id)
        .bind(c.chunk_index)
        .bind(&c.heading_path)
        .bind(&c.chunk_text)
        .bind(&chunk_hash)
        .bind(char_count)
        .bind(reused)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if reused.is_none() {
            pending_embed.push((row.0, c.chunk_text.clone()));
        }
        indexed += 1;
    }

    tx.commit().await.map_err(|e| e.to_string())?;

    // Best-effort local embeddings for the chunks that could not reuse one,
    // AFTER commit so the FTS index is never held hostage by the (slower)
    // embedding step. On any failure the embedding column simply stays NULL and
    // the embed-backfill endpoint catches up later — search falls back to plain
    // FTS meanwhile.
    if !pending_embed.is_empty() {
        let chunk_ids: Vec<i64> = pending_embed.iter().map(|(id, _)| *id).collect();
        let texts: Vec<String> = pending_embed.iter().map(|(_, t)| t.clone()).collect();
        if let Some(embs) = crate::embed::embed_passages(texts).await {
            if embs.len() == chunk_ids.len() {
                let literals: Vec<String> =
                    embs.iter().map(|e| crate::embed::vector_literal(e)).collect();
                if let Err(e) = crate::embed::update_chunk_embeddings(pool, &chunk_ids, &literals).await
                {
                    crate::log_err("ingest_document embed update", &e);
                }
            } else {
                crate::log_err(
                    "ingest_document embed",
                    &format!("embedding count mismatch: {} != {}", embs.len(), chunk_ids.len()),
                );
            }
        }
    }

    Ok(IngestResult { indexed, source_path: doc.source_path.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_content_is_none() {
        assert!(document_for_content("a/b.md", "   ").is_none());
    }

    #[test]
    fn document_fields_stable() {
        let d = document_for_content("my-project/x.md", "# H\nbody").unwrap();
        assert_eq!(d.title, "x.md");
        assert_eq!(d.category, "general");
        assert_eq!(d.language, "en");
        // content_hash = sha1("my-project/x.md|# H\nbody")
        assert_eq!(d.content_hash, sha1_hex("my-project/x.md|# H\nbody"));
    }
}
