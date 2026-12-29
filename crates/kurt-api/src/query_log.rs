// Fase 4 (feature 2): fire-and-forget query-logning til agent_knowledge.query_log.
// Kaldes fra agent_query og knowledge_search EFTER at svaret er klart; insertet
// koerer i en tokio::spawn-task og en fejl logges kun (log_err) — den kan aldrig
// faelde eller forsinke selve requesten.
//
// top_score er kun meningsfuld for endpoint="search" (topkandidatens
// hybrid/RRF-score); agent_query sender ALTID None (migration 0005).

use crate::AppState;

/// Matcher CHECK-constrainten i 0005 (question 1..4000 tegn).
const MAX_LOGGED_QUESTION_CHARS: usize = 4000;

#[allow(clippy::too_many_arguments)]
pub fn log_query(
    st: &AppState,
    endpoint: &'static str,
    question: &str,
    project: &str,
    agent_digest: &str,
    result_count: i64,
    top_score: Option<f64>,
    duration_ms: u128,
) {
    let question: String = question.chars().take(MAX_LOGGED_QUESTION_CHARS).collect();
    if question.is_empty() {
        return; // handlers afviser tomme spoergsmaal foer log-kaldet; belt-and-braces
    }
    let pool = st.pool.clone();
    let project = if project.trim().is_empty() { None } else { Some(project.to_string()) };
    // Samme identitetsform som facts.rs' fallback: nøglen selv må aldrig logges.
    let agent = format!("key:{}", &agent_digest[..12.min(agent_digest.len())]);
    let result_count = i32::try_from(result_count).unwrap_or(i32::MAX);
    let duration_ms = i32::try_from(duration_ms).unwrap_or(i32::MAX);
    tokio::spawn(async move {
        if let Err(e) = sqlx::query(
            "INSERT INTO agent_knowledge.query_log
               (endpoint, question, project, agent, result_count, top_score, duration_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(endpoint)
        .bind(&question)
        .bind(&project)
        .bind(&agent)
        .bind(result_count)
        .bind(top_score)
        .bind(duration_ms)
        .execute(&pool)
        .await
        {
            crate::log_err("query_log insert", &e);
        }
    });
}
