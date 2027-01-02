// DeepSeek LLM gateway helpers and semantic reranking for kurt-api.

use crate::{embed, scope, AppState};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub(crate) enum DeepSeekError {
    Unconfigured,
    Timeout,
    Transport(String),
    HttpStatus(u16),
    InvalidBody(String),
}

impl DeepSeekError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Unconfigured => "AI gateway is not configured".to_string(),
            Self::Timeout => "AI gateway request timed out".to_string(),
            Self::Transport(e) => e.clone(),
            Self::HttpStatus(code) => format!("AI gateway returned HTTP {code}"),
            Self::InvalidBody(e) => format!("invalid JSON from AI gateway: {e}"),
        }
    }
}

/// Calls ai-gateway `/api/ai/internal/agent-query` and returns `.answer` with
/// typed error categories so fail-open callers can report exact skip reasons.
pub(crate) async fn call_deepseek_detailed(
    st: &AppState,
    system: &str,
    user: &str,
) -> Result<String, DeepSeekError> {
    if st.cfg.ai_gateway_url.trim().is_empty() || st.cfg.ai_gateway_service_key.trim().is_empty() {
        return Err(DeepSeekError::Unconfigured);
    }
    let url = format!("{}/api/ai/internal/agent-query", st.cfg.ai_gateway_url);
    let resp = st
        .http
        .post(&url)
        .header("Content-Type", "application/json")
        .header("x-service-key", &st.cfg.ai_gateway_service_key)
        .json(&json!({ "system": system, "user": user, "model": st.cfg.deepseek_model }))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                DeepSeekError::Timeout
            } else {
                DeepSeekError::Transport(e.to_string())
            }
        })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(DeepSeekError::HttpStatus(status.as_u16()));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| DeepSeekError::InvalidBody(e.to_string()))?;
    Ok(v.get("answer").and_then(|a| a.as_str()).unwrap_or("").to_string())
}

/// Calls ai-gateway `/api/ai/internal/agent-query` and returns `.answer`.
pub(crate) async fn call_deepseek(
    st: &AppState,
    system: &str,
    user: &str,
) -> Result<String, String> {
    call_deepseek_detailed(st, system, user)
        .await
        .map_err(|e| e.message())
}

/// Reranks hits in batches of 10 via DeepSeek (or locally when
/// `KURT_RERANKER=local*`). Best-effort: on failure keeps incoming order.
pub(crate) async fn semantic_rank(
    st: &AppState,
    query: &str,
    hits: Vec<scope::SearchHit>,
) -> Vec<scope::SearchHit> {
    if st.cfg.disable_semantic_ranking || hits.is_empty() {
        return hits;
    }
    if embed::local_rerank_enabled() {
        return local_rerank_hits(query, hits).await;
    }
    let mut out: Vec<scope::SearchHit> = Vec::new();
    let mut idxs: Vec<scope::SearchHit> = hits;
    let batch_size = 10;
    let mut i = 0;
    while i < idxs.len() {
        let end = (i + batch_size).min(idxs.len());
        let batch: Vec<&scope::SearchHit> = idxs[i..end].iter().collect();
        let texts: Vec<String> = batch
            .iter()
            .enumerate()
            .map(|(j, c)| {
                let hp = if c.heading_path.is_empty() {
                    "Top"
                } else {
                    &c.heading_path
                };
                let t: String = c.chunk_text.chars().take(500).collect();
                format!("[{j}] {hp}:\n{t}")
            })
            .collect();
        let prompt = format!(
            "Rank these documentation chunks by relevance to the query. Return JSON array of indices ordered by relevance (most relevant first). Only include relevant indices.\n\nQuery: \"{}\"\n\nChunks:\n{}\n\nReturn ONLY: {{\"ranking\": [0, 2, 1, ...]}}",
            query,
            texts.join("\n\n---\n\n")
        );
        let ranked_order: Option<Vec<usize>> = call_deepseek_ranker(st, &prompt).await.ok();
        match ranked_order {
            Some(order) => {
                let mut taken = vec![false; batch.len()];
                let base = i;
                for k in order {
                    if k < batch.len() && !taken[k] {
                        taken[k] = true;
                        out.push(clone_hit(&idxs[base + k]));
                    }
                }
                for (k, was) in taken.iter().enumerate() {
                    if !was {
                        out.push(clone_hit(&idxs[base + k]));
                    }
                }
            }
            None => {
                for h in &idxs[i..end] {
                    out.push(clone_hit(h));
                }
            }
        }
        i = end;
    }
    idxs.clear();
    out
}

/// Local cross-encoder rerank of the top-20 hits; tail keeps its order.
/// Unlisted and beyond-20 hits are appended so no candidate is ever dropped.
async fn local_rerank_hits(query: &str, hits: Vec<scope::SearchHit>) -> Vec<scope::SearchHit> {
    let top_n = hits.len().min(20);
    let docs: Vec<String> = hits[..top_n]
        .iter()
        .map(|c| {
            let hp = if c.heading_path.is_empty() {
                "Top"
            } else {
                &c.heading_path
            };
            let t: String = c.chunk_text.chars().take(500).collect();
            format!("{hp}:\n{t}")
        })
        .collect();
    match embed::rerank_local(query.to_string(), docs).await {
        Some(order) => {
            let mut out: Vec<scope::SearchHit> = Vec::with_capacity(hits.len());
            let mut taken = vec![false; top_n];
            for k in order {
                if k < top_n && !taken[k] {
                    taken[k] = true;
                    out.push(clone_hit(&hits[k]));
                }
            }
            for (k, was) in taken.iter().enumerate() {
                if !was {
                    out.push(clone_hit(&hits[k]));
                }
            }
            out.extend(hits.into_iter().skip(top_n));
            out
        }
        None => hits,
    }
}

fn clone_hit(h: &scope::SearchHit) -> scope::SearchHit {
    scope::SearchHit {
        source_path: h.source_path.clone(),
        heading_path: h.heading_path.clone(),
        chunk_text: h.chunk_text.clone(),
    }
}

pub(crate) async fn call_deepseek_ranker(st: &AppState, prompt: &str) -> Result<Vec<usize>, String> {
    let url = format!("{}/api/ai/internal/agent-query", st.cfg.ai_gateway_url);
    let resp = st
        .http
        .post(&url)
        .header("x-service-key", &st.cfg.ai_gateway_service_key)
        .json(&json!({
            "system": "You rank document chunks by relevance. Return ONLY valid JSON. No explanation.",
            "user": prompt,
            "model": st.cfg.deepseek_model
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    let answer = v.get("answer").and_then(|a| a.as_str()).unwrap_or("");
    let parsed: Value = serde_json::from_str(answer)
        .or_else(|_| {
            if let (Some(s), Some(e)) = (answer.find('{'), answer.rfind('}')) {
                serde_json::from_str(&answer[s..=e])
            } else {
                serde_json::from_str::<Value>("")
            }
        })
        .map_err(|e| e.to_string())?;
    let ranking = parsed
        .get("ranking")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(ranking
        .iter()
        .filter_map(|x| x.as_u64().map(|u| u as usize))
        .collect())
}
