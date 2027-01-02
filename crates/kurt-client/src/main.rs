//! `kurt` — unified CLI and stdio MCP server.
//!
//!   kurt health | projects | query | search | facts | view | list | write | review | delete | observe
//!   kurt hook-context
//!   kurt mcp serve

use kurt_client::alias::{infer_project, normalize_project_alias};
use kurt_client::hook::run_hook_context;
use kurt_client::mcp::{self, Backend};
use kurt_client::Kurt;
use serde_json::{json, Value};
use std::io::{BufReader, Write};

const TOOLS: &str = include_str!("tools.json");

struct KurtBackend {
    kurt: Kurt,
}

fn ok(text: String) -> Value { json!({ "content": [{ "type": "text", "text": text }] }) }
fn err(text: String) -> Value { json!({ "content": [{ "type": "text", "text": text }], "isError": true }) }
fn pretty(v: &Value) -> String { serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()) }
fn s<'a>(a: &'a Value, k: &str) -> Option<&'a str> { a.get(k).and_then(Value::as_str) }
fn i(a: &Value, k: &str) -> Option<i64> { a.get(k).and_then(Value::as_i64) }

impl Backend for KurtBackend {
    fn name(&self) -> &str { "kurt" }
    fn version(&self) -> &str { env!("CARGO_PKG_VERSION") }
    fn tools(&self) -> Value { serde_json::from_str(TOOLS).expect("tools.json") }

    fn call(&self, name: &str, a: &Value) -> Value {
        let r = match name {
            "kurt_health" => self.kurt.health().map(|v| pretty(&v)),
            "kurt_projects" => self.kurt.projects().map(|v| pretty(&v)),
            "kurt_query" => match s(a, "question") {
                Some(q) => {
                    let norm_p = s(a, "project").map(normalize_project_alias);
                    self.kurt.query(q, norm_p.as_deref(), i(a, "max_files")).map(|v| pretty(&v))
                }
                None => Err("kurt_query: 'question' is required".into()),
            },
            "kurt_search" => match s(a, "query") {
                Some(q) => {
                    let lim = i(a, "limit");
                    let fast = a.get("fast").and_then(Value::as_bool).unwrap_or(false);
                    let dedup = a
                        .get("dedup_by_doc")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let proj = s(a, "project")
                        .map(normalize_project_alias)
                        .filter(|p| !p.is_empty())
                        .or_else(|| infer_project(q));
                    self.kurt
                        .search_with_options(q, proj.as_deref(), lim, fast, dedup)
                        .map(|v| pretty(&v))
                }
                None => Err("kurt_search: 'query' is required".into()),
            },
            "kurt_facts" => {
                let norm_p = s(a, "project").map(normalize_project_alias);
                self.kurt.facts(
                    s(a, "subject"),
                    norm_p.as_deref(),
                    s(a, "query"),
                    a.get("include_invalidated").and_then(Value::as_bool).unwrap_or(false),
                    i(a, "limit"),
                ).map(|v| pretty(&v))
            }
            "kurt_decisions" => {
                let topic = s(a, "topic");
                let proj = s(a, "project")
                    .map(normalize_project_alias)
                    .filter(|p| !p.is_empty())
                    .or_else(|| topic.and_then(infer_project));
                self.kurt.decisions(
                    topic,
                    proj.as_deref(),
                    i(a, "limit"),
                    a.get("include_superseded").and_then(Value::as_bool).unwrap_or(false),
                ).map(|v| pretty(&v))
            }
            "kurt_observe" => {
                let mut body = a.clone();
                if let Some(p) = body.get("project").and_then(Value::as_str).map(normalize_project_alias) {
                    body["project"] = json!(p);
                }
                self.kurt.observe(body).map(|v| pretty(&v))
            }
            "kurt_retract" => match i(a, "id") {
                Some(id) => self
                    .kurt
                    .retract_fact(id, s(a, "reason"), i(a, "superseded_by"), s(a, "agent"))
                    .map(|v| pretty(&v)),
                None => Err("kurt_retract: 'id' is required".into()),
            },
            "kurt_verify" => match i(a, "id") {
                Some(id) => self
                    .kurt
                    .verify_fact(
                        id,
                        s(a, "verified_against"),
                        a.get("confidence").and_then(Value::as_f64),
                        s(a, "agent"),
                    )
                    .map(|v| pretty(&v)),
                None => Err("kurt_verify: 'id' is required".into()),
            },
            "kurt_reconcile" => {
                let ids = a.get("fact_ids").and_then(Value::as_array).map(|arr| {
                    arr.iter().filter_map(Value::as_i64).collect::<Vec<_>>()
                });
                let proj = s(a, "project").map(normalize_project_alias);
                let dry_run = a.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
                self.kurt
                    .reconcile_pending(ids, proj.as_deref(), i(a, "limit"), dry_run)
                    .map(|v| pretty(&v))
            }
            "kurt_audit" => {
                let proj = s(a, "project").map(normalize_project_alias);
                self.kurt
                    .facts_audit(proj.as_deref(), i(a, "stale_days"), i(a, "limit"))
                    .map(|v| pretty(&v))
            }
            "kurt_digest" => match s(a, "text") {
                Some(text) => {
                    let proj = s(a, "project").map(normalize_project_alias);
                    let dry_run = a.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
                    self.kurt
                        .digest(
                            text,
                            proj.as_deref(),
                            s(a, "source"),
                            i(a, "max_candidates"),
                            dry_run,
                        )
                        .map(|v| pretty(&v))
                }
                None => Err("kurt_digest: 'text' is required".into()),
            },
            "kurt_write" => match (s(a, "path"), s(a, "content"), s(a, "project")) {
                (Some(p), Some(c), Some(pr_raw)) => {
                    let pr = normalize_project_alias(pr_raw);
                    let tags = a.get("tags").and_then(Value::as_array)
                        .map(|t| t.iter().filter_map(Value::as_str).map(String::from).collect())
                        .unwrap_or_default();
                    let mut review: Vec<String> = self.kurt.jev_review(c, &pr);
                    review.extend(self.kurt.jev_contradictions(c, &pr, s(a, "description").unwrap_or(""), p));
                    self.kurt
                        .write(p, c, &pr, s(a, "description").unwrap_or(""), tags)
                        .map(|(v, warn)| {
                            let mut out = pretty(&v);
                            for w in review.iter().chain(warn.iter()) {
                                out.push_str("\n\n");
                                out.push_str(w);
                            }
                            out
                        })
                }
                _ => Err("kurt_write: 'path', 'content', and 'project' are required".into()),
            },
            other => Err(format!("unknown tool: {other}")),
        };
        match r { Ok(t) => ok(t), Err(e) => err(format!("kurt: {e}")) }
    }

    fn ready_message(&self) -> Option<String> { Some("kurt MCP ready".into()) }
}

fn usage() -> ! {
    eprintln!(
"kurt — unified CLI and MCP server for Kurt

  kurt health
  kurt projects
  kurt query   <question> [--project P] [--max-files N]
  kurt search  <query> [--project P] [--limit N] [--fast] [--dedup]
  kurt facts   [--subject S] [--project P] [--query Q] [--include-invalidated] [--limit N]
  kurt decisions [topic] [--project P] [--limit N] [--include-superseded] [--format json|md]
  kurt retract <id> [--reason R] [--superseded-by ID] [--agent A]
  kurt verify  <id> [--verified-against V] [--confidence C] [--agent A]
  kurt move    <id> [--project P | --global] [--subject S] [--agent A]
  kurt reconcile [--project P] [--ids 1,2,3] [--limit N] [--dry-run]
  kurt audit   [--project P] [--stale-days N] [--limit N]
  kurt digest  [--text T | < stdin] [--project P] [--source S] [--max N] [--dry-run]
  kurt ui      [--port 3118] [--no-open]   (standalone local Sci-Fi HUD)
  kurt hook-context                      (agent pre_llm_call hook, fail-open)
  kurt view    <path>
  kurt list    <term>
  kurt write   --path P --project PR --description D [--tags a,b] < body.md
  kurt review  --project PR [--description D --path P] < body.md
  kurt delete  --path P
  kurt observe --statement S --subject SU [--project P] [--source SO] [--verified_against V] [--agent A]
  kurt session start --session-id ID --project P [--tool T]
  kurt session end   --session-id ID [--summary S]
  kurt mcp serve

Configure via KURT_API_URL / KURT_API_KEY env vars or ~/.config/kurt/kurt.toml.");
    std::process::exit(2)
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn emit(r: Result<Value, String>) -> ! {
    match r {
        Ok(v) => { println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()); std::process::exit(0) }
        Err(e) => { eprintln!("kurt: {e}"); std::process::exit(1) }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() { usage() }
    if args[0] == "hook-context" {
        if let Ok(kurt) = Kurt::new() {
            if let Some(out) = run_hook_context(&kurt) {
                println!("{out}");
            }
        }
        std::process::exit(0);
    }
    let kurt = match Kurt::new() {
        Ok(k) => k,
        Err(e) => { eprintln!("{e}"); std::process::exit(1) }
    };
    match args[0].as_str() {
        "ui" => {
            let port: u16 = flag(&args, "--port")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3118);
            let open_browser = !args.iter().any(|x| x == "--no-open");
            if let Err(e) = kurt_client::ui_server::serve_ui(std::sync::Arc::new(kurt), port, open_browser) {
                eprintln!("kurt: {e}");
                std::process::exit(1);
            }
        }
        "mcp" => {
            if args.get(1).map(String::as_str) != Some("serve") { usage() }
            let b = KurtBackend { kurt };
            if let Some(l) = b.ready_message() { eprintln!("{l}"); }
            mcp::serve(&b, BufReader::new(std::io::stdin()), std::io::stdout());
        }
        "health" => emit(kurt.health()),
        "projects" => emit(kurt.projects()),
        "query" => {
            let q = args.get(1).filter(|a| !a.starts_with("--")).cloned().unwrap_or_else(|| usage());
            let norm_p = flag(&args, "--project").map(|p| normalize_project_alias(&p));
            emit(kurt.query(&q, norm_p.as_deref(), flag(&args, "--max-files").and_then(|v| v.parse().ok())))
        }
        "search" => {
            let q = args.get(1).filter(|a| !a.starts_with("--")).cloned().unwrap_or_else(|| usage());
            let lim = flag(&args, "--limit").and_then(|v| v.parse().ok());
            let fast = args.iter().any(|x| x == "--fast");
            let dedup = args.iter().any(|x| x == "--dedup" || x == "--dedup-by-doc");
            let proj = flag(&args, "--project")
                .map(|p| normalize_project_alias(&p))
                .filter(|p| !p.is_empty())
                .or_else(|| infer_project(&q));
            emit(kurt.search_with_options(&q, proj.as_deref(), lim, fast, dedup))
        }
        "session" => {
            let sub = args.get(1).cloned().unwrap_or_else(|| usage());
            let sid = flag(&args, "--session-id").unwrap_or_else(|| usage());
            match sub.as_str() {
                "start" => emit(kurt.session_start(&sid,
                    &normalize_project_alias(&flag(&args, "--project").unwrap_or_else(|| usage())),
                    &flag(&args, "--tool").unwrap_or_else(|| "agent".into()))),
                "end" => emit(kurt.session_end(&sid, flag(&args, "--summary").as_deref())),
                _ => usage(),
            }
        }
        "facts" => {
            let norm_p = flag(&args, "--project").map(|p| normalize_project_alias(&p));
            emit(kurt.facts(
                flag(&args, "--subject").as_deref(),
                norm_p.as_deref(),
                flag(&args, "--query").as_deref(),
                args.iter().any(|x| x == "--include-invalidated"),
                flag(&args, "--limit").and_then(|v| v.parse().ok()),
            ))
        }
        "decisions" => {
            let topic = args.get(1).filter(|a| !a.starts_with("--")).cloned();
            let proj = flag(&args, "--project")
                .map(|p| normalize_project_alias(&p))
                .filter(|p| !p.is_empty())
                .or_else(|| topic.as_deref().and_then(infer_project));
            let fmt = flag(&args, "--format").unwrap_or_else(|| "json".into());
            let res = kurt.decisions(
                topic.as_deref(),
                proj.as_deref(),
                flag(&args, "--limit").and_then(|v| v.parse().ok()),
                args.iter().any(|x| x == "--include-superseded"),
            );
            if fmt.eq_ignore_ascii_case("md") {
                match res {
                    Ok(v) => {
                        let md = v.get("brief_markdown").and_then(Value::as_str).unwrap_or("");
                        println!("{md}");
                        std::process::exit(0);
                    }
                    Err(e) => {
                        eprintln!("kurt: {e}");
                        std::process::exit(1);
                    }
                }
            }
            emit(res)
        }
        "view" => emit(kurt.md_view(&args.get(1).cloned().unwrap_or_else(|| usage()))),
        "list" => emit(kurt.md_list(&args.get(1).cloned().unwrap_or_else(|| usage()))),
        "observe" => {
            let mut b = json!({});
            for k in ["statement", "subject", "project", "source", "verified_against", "agent"] {
                if let Some(v) = flag(&args, &format!("--{k}")) {
                    if k == "project" {
                        b[k] = json!(normalize_project_alias(&v));
                    } else {
                        b[k] = json!(v);
                    }
                }
            }
            emit(kurt.observe(b))
        }
        "retract" => {
            let id: i64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
            emit(kurt.retract_fact(
                id,
                flag(&args, "--reason").as_deref(),
                flag(&args, "--superseded-by").and_then(|v| v.parse().ok()),
                flag(&args, "--agent").as_deref(),
            ))
        }
        "verify" => {
            let id: i64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
            emit(kurt.verify_fact(
                id,
                flag(&args, "--verified-against").as_deref(),
                flag(&args, "--confidence").and_then(|v| v.parse().ok()),
                flag(&args, "--agent").as_deref(),
            ))
        }
        "move" => {
            let id: i64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
            let is_global = args.iter().any(|x| x == "--global");
            let proj = if is_global {
                None
            } else {
                flag(&args, "--project").map(|p| normalize_project_alias(&p))
            };
            if !is_global && proj.is_none() && flag(&args, "--subject").is_none() {
                usage();
            }
            emit(kurt.move_fact(
                id,
                proj.as_deref(),
                flag(&args, "--subject").as_deref(),
                flag(&args, "--agent").as_deref(),
            ))
        }
        "reconcile" => {
            let ids = flag(&args, "--ids").map(|raw| {
                raw.split(',')
                    .filter_map(|s| s.trim().parse::<i64>().ok())
                    .collect::<Vec<_>>()
            });
            let proj = flag(&args, "--project").map(|p| normalize_project_alias(&p));
            let lim = flag(&args, "--limit").and_then(|v| v.parse().ok());
            let dry_run = args.iter().any(|x| x == "--dry-run");
            emit(kurt.reconcile_pending(ids, proj.as_deref(), lim, dry_run))
        }
        "audit" => {
            let proj = flag(&args, "--project").map(|p| normalize_project_alias(&p));
            let stale_days = flag(&args, "--stale-days").and_then(|v| v.parse().ok());
            let lim = flag(&args, "--limit").and_then(|v| v.parse().ok());
            emit(kurt.facts_audit(proj.as_deref(), stale_days, lim))
        }
        "digest" => {
            let text = match flag(&args, "--text") {
                Some(t) => t,
                None => {
                    let mut buf = String::new();
                    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).is_err()
                        || buf.trim().is_empty()
                    {
                        eprintln!("kurt: provide --text or pipe input on stdin");
                        std::process::exit(1);
                    }
                    buf
                }
            };
            let proj = flag(&args, "--project").map(|p| normalize_project_alias(&p));
            let max_c = flag(&args, "--max").and_then(|v| v.parse().ok());
            let dry_run = args.iter().any(|x| x == "--dry-run");
            emit(kurt.digest(&text, proj.as_deref(), flag(&args, "--source").as_deref(), max_c, dry_run))
        }
        "delete" => emit(kurt.delete(&flag(&args, "--path").unwrap_or_else(|| usage()))),
        "review" => {
            let project = normalize_project_alias(&flag(&args, "--project").unwrap_or_else(|| usage()));
            let mut content = String::new();
            if std::io::Read::read_to_string(&mut std::io::stdin(), &mut content).is_err() || content.trim().is_empty() {
                eprintln!("kurt: content is read from stdin and was empty");
                std::process::exit(1);
            }
            let mut w = kurt.jev_review(&content, &project);
            w.extend(kurt.jev_contradictions(&content, &project, &flag(&args, "--description").unwrap_or_default(), &flag(&args, "--path").unwrap_or_default()));
            if w.is_empty() { println!("kurt: no review warnings"); }
            for l in &w { println!("kurt: {l}"); }
            std::process::exit(0);
        }
        "write" => {
            let path = flag(&args, "--path").unwrap_or_else(|| usage());
            let project = normalize_project_alias(&flag(&args, "--project").unwrap_or_else(|| usage()));
            let desc = flag(&args, "--description").unwrap_or_default();
            let tags: Vec<String> = flag(&args, "--tags").map(|t| t.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
            let mut content = String::new();
            if std::io::Read::read_to_string(&mut std::io::stdin(), &mut content).is_err() || content.trim().is_empty() {
                eprintln!("kurt: content is read from stdin and was empty");
                std::process::exit(1);
            }
            for w in kurt.jev_review(&content, &project).into_iter().chain(kurt.jev_contradictions(&content, &project, &desc, &path)) {
                eprintln!("kurt: {w}");
            }
            match kurt.write(&path, &content, &project, &desc, tags) {
                Ok((v, warn)) => {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    if let Some(w) = warn {
                        let _ = writeln!(std::io::stderr(), "\nkurt: {w}");
                        std::process::exit(3);
                    }
                }
                Err(e) if e.starts_with("rejected") || e.starts_with("afvist") => { eprintln!("kurt: {e}"); std::process::exit(3) }
                Err(e) => { eprintln!("kurt: {e}"); std::process::exit(1) }
            }
        }
        _ => usage(),
    }
}
