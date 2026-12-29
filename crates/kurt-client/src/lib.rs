//! Core client library for `kurt`: config, API calls, path validation, and optional review.

pub mod alias;
#[allow(dead_code, clippy::all)]
pub mod fang_gate;
#[allow(dead_code, clippy::all)]
pub mod fang_path_scope;
pub mod hook;
pub mod http;
pub mod mcp;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

const DEFAULT_API: &str = "http://127.0.0.1:3115/api/agent";
const DEFAULT_MD: &str = "http://127.0.0.1:3115/md-index/api";

/// Resolves the config file path: `KURT_CONFIG` env var, then user config dir
/// (`$HOME/.config/kurt/kurt.toml` or `%USERPROFILE%\.config\kurt\kurt.toml`),
/// then `/etc/kurt/kurt.toml`.
pub fn resolve_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("KURT_CONFIG") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let user_cfg = PathBuf::from(home).join(".config").join("kurt").join("kurt.toml");
        if user_cfg.exists() {
            return user_cfg;
        }
    }
    PathBuf::from("/etc/kurt/kurt.toml")
}

/// Hvilken nøgleklasse en operation kræver. Kalderen vælger aldrig selv.
#[derive(Clone, Copy, PartialEq)]
pub enum Need {
    /// Læsning: en projekt-scoped nøgle er nok (admin virker også).
    Read,
    /// Skrivning og md-index: kræver AGENT_ADMIN_API_KEYS, ellers 403.
    Admin,
}

pub struct Kurt {
    client: reqwest::blocking::Client,
    api: String,
    md: String,
    admin_key: String,
}

/// Minimal key=value reader for the top-level section of `kurt.toml`.
fn read_config() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string(resolve_config_path()) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                break;
            }
            if let Some((k, v)) = line.split_once('=') {
                out.push((
                    k.trim().to_string(),
                    v.trim().trim_matches('"').to_string(),
                ));
            }
        }
    }
    out
}

/// Reads key=value entries from a named `[section]` in `kurt.toml`.
pub(crate) fn read_section(section: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let target = format!("[{section}]");
    let mut in_section = false;
    if let Ok(text) = std::fs::read_to_string(resolve_config_path()) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                in_section = line == target;
                continue;
            }
            if in_section {
                if let Some((k, v)) = line.split_once('=') {
                    out.push((
                        k.trim().trim_matches('"').to_string(),
                        v.trim().trim_matches('"').to_string(),
                    ));
                }
            }
        }
    }
    out
}

/// Tilfoej API-stien hvis kalderen kun gav en base-URL.
fn normalize(url: String, suffix: &str) -> String {
    let trimmed = url.trim_end_matches('/').to_string();
    if trimmed.ends_with(suffix) { trimmed } else { format!("{trimmed}{suffix}") }
}

fn cfg_get(cfg: &[(String, String)], key: &str) -> Option<String> {
    cfg.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

impl Kurt {
    pub fn new() -> Result<Self, String> {
        let cfg = read_config();
        // KURT_URL/MD_INDEX_URL er navnene mcp-hub'en saetter; KURT_API_URL er
        // vores eget. Begge accepteres, saa binaeren er drop-in i hub'en.
        let api = std::env::var("KURT_API_URL")
            .ok()
            .or_else(|| std::env::var("KURT_URL").ok())
            .filter(|v| !v.is_empty())
            .or_else(|| cfg_get(&cfg, "api_url"))
            .unwrap_or_else(|| DEFAULT_API.to_string());
        let md = std::env::var("MD_INDEX_URL")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| cfg_get(&cfg, "md_index_url"))
            .unwrap_or_else(|| DEFAULT_MD.to_string());
        // mcp-hub'en sender BASE-URL'er uden sti (den gamle Node-shim satte selv
        // "/api/agent" og "/md-index/api" paa). Vores config indeholder den fulde
        // sti. Begge former accepteres, saa binaeren er drop-in begge steder.
        let api = normalize(api, "/api/agent");
        let md = normalize(md, "/md-index/api");
        let admin_key = resolve_admin_key(&cfg)?;
        Ok(Self { client: http::client(), api, md, admin_key })
    }

    fn call(&self, need: Need, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        let _ = need; // admin-nøglen dækker begge klasser; Need dokumenterer kravet
        let url = if let Some(rest) = path.strip_prefix("md:") {
            format!("{}{}", self.md, rest)
        } else {
            format!("{}{}", self.api, path)
        };
        let payload = body.map(|b| b.to_string());
        let resp = http::request(
            &self.client,
            method,
            &url,
            &[("x-api-key", self.admin_key.as_str()), ("Content-Type", "application/json")],
            payload,
            Some(Duration::from_secs(60)),
        )?;
        if resp.status == 403 {
            return Err("403 — operationen kraever en administrativ agent-noegle".into());
        }
        if !(200..300).contains(&resp.status) {
            return Err(format!("HTTP {} — {}", resp.status, resp.text.chars().take(300).collect::<String>()));
        }
        serde_json::from_str(&resp.text).map_err(|e| format!("ugyldigt JSON-svar: {e}"))
    }

    pub fn post_with_timeout(&self, path: &str, body: Value, timeout: Duration) -> Result<Value, String> {
        let url = format!("{}{}", self.api, path);
        let resp = http::request(
            &self.client,
            "POST",
            &url,
            &[("x-api-key", self.admin_key.as_str()), ("Content-Type", "application/json")],
            Some(body.to_string()),
            Some(timeout),
        )?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("HTTP {}", resp.status));
        }
        serde_json::from_str(&resp.text).map_err(|e| format!("ugyldigt JSON-svar: {e}"))
    }

    pub fn health(&self) -> Result<Value, String> { self.call(Need::Read, "GET", "/health", None) }
    pub fn projects(&self) -> Result<Value, String> { self.call(Need::Read, "GET", "/projects", None) }

    pub fn query(&self, question: &str, project: Option<&str>, max_files: Option<i64>) -> Result<Value, String> {
        let mut b = json!({ "question": question });
        if let Some(p) = project { b["project"] = json!(p); }
        if let Some(m) = max_files { b["max_files"] = json!(m); }
        // POST /api/agent/query (semantisk soegning); /context er GET-only -> POST gav 405
        self.call(Need::Read, "POST", "/query", Some(b))
    }

    pub fn search(&self, query: &str, project: Option<&str>, limit: Option<i64>) -> Result<Value, String> {
        let mut b = json!({ "query": query });
        if let Some(p) = project.map(str::trim).filter(|p| !p.is_empty()) {
            b["project"] = json!(p);
        }
        if let Some(l) = limit {
            b["limit"] = json!(l);
        }
        self.call(Need::Read, "POST", "/knowledge/search", Some(b))
    }

    pub fn facts(
        &self,
        subject: Option<&str>,
        project: Option<&str>,
        query: Option<&str>,
        include_invalidated: bool,
        limit: Option<i64>,
    ) -> Result<Value, String> {
        // Forward ALLE parametre som API'et forstaar. Tidligere blev query,
        // include_invalidated og limit droppet — saa var superseded/invaliderede
        // fakta uopnaaelige via vaerktoejet selv om skemaet lovede dem (data-tab).
        let mut b = json!({});
        if let Some(s) = subject { b["subject"] = json!(s); }
        if let Some(p) = project { b["project"] = json!(p); }
        if let Some(q) = query { b["query"] = json!(q); }
        if include_invalidated { b["include_invalidated"] = json!(true); }
        if let Some(l) = limit { b["limit"] = json!(l); }
        self.call(Need::Read, "POST", "/facts", Some(b))
    }

    pub fn observe(&self, body: Value) -> Result<Value, String> {
        self.call(Need::Admin, "POST", "/observe", Some(body))
    }

    pub fn md_view(&self, path: &str) -> Result<Value, String> {
        self.call(Need::Admin, "GET", &format!("md:/view?path={}", urlencode(path)), None)
    }

    /// Sessions-bogfoering (agent_sessions). Bruges af hook-scriptene, saa de
    /// ikke skal slaa noegler op med `docker exec` som foer.
    pub fn session_start(&self, session_id: &str, project: &str, tool: &str) -> Result<Value, String> {
        self.call(Need::Read, "POST", "/sessions/start",
            Some(json!({ "session_id": session_id, "project": project, "tool_name": tool })))
    }

    pub fn session_end(&self, session_id: &str, summary: Option<&str>) -> Result<Value, String> {
        let mut b = json!({ "session_id": session_id });
        if let Some(s) = summary { b["summary"] = json!(s); }
        self.call(Need::Read, "POST", "/sessions/end", Some(b))
    }

    pub fn md_list(&self, q: &str) -> Result<Value, String> {
        self.call(Need::Admin, "GET", &format!("md:/list?q={}", urlencode(q)), None)
    }

    /// Skriv en note. Dette er stedet hvor `kurt` adskiller sig fra alt der kom før:
    /// stien forhaandstjekkes, og efter skrivningen efterproeves det at noten
    /// faktisk kan hentes af soegningen.
    pub fn write(&self, path: &str, content: &str, project: &str, description: &str, tags: Vec<String>)
        -> Result<(Value, Option<String>), String>
    {
        if let Some(problem) = self.precheck_path(path)? {
            return Err(problem);
        }
        let body = json!({
            "path": path, "content": content, "project": project,
            "description": description, "tags": tags
        });
        // Toerkoersel foerst: serveren siger om stien er inden for projektets
        // soegescope, UDEN at skrive. Er den ikke, naegter vi -- en note der ikke
        // kan findes igen, er vaerre end ingen note. En gammel server uden
        // dry_run skriver bare; det ses paa at svaret mangler "dry_run", og saa
        // er noten allerede skrevet og vi skriver ikke igen.
        let mut probe = body.clone();
        probe["dry_run"] = json!(true);
        let pre = self.call(Need::Admin, "POST", "/write", Some(probe))?;
        if pre.get("dry_run").and_then(Value::as_bool) != Some(true) {
            return Ok((pre, self.verify_retrievable(path, project)));
        }
        if let Some(w) = pre.get("warning").and_then(Value::as_str) {
            return Err(format!("afvist, intet skrevet — {w}"));
        }
        let res = self.call(Need::Admin, "POST", "/write", Some(body))?;
        Ok((res, self.verify_retrievable(path, project)))
    }

    /// Slet en note (fil + indeks) via POST /delete. Bruges til at rydde op efter
    /// fejlskrivninger; serveren nægter stier uden for write_root.
    pub fn delete(&self, path: &str) -> Result<Value, String> {
        self.call(Need::Admin, "POST", "/delete", Some(json!({ "path": path })))
    }

    /// Jev laeser noten igennem FOER den skrives, og siger hvad en laeser om et halvt
    /// aar vil savne. Tre spoergsmaal i ét kald (docs: spekulativ fan-out):
    ///   metode   -- staar der hvordan/hvornaar tallene er fundet, saa de kan koeres igen?
    ///   tilstand -- paastaar noten en NUVAERENDE tilstand der kan aendre sig, uden dato?
    ///              (den slags hoerer i `kurt observe`/facts med gyldighedsperiode)
    ///   projekt  -- hvilket registreret projekt handler den om? (fanger forkert --project)
    /// Advarsler, aldrig blokering: Jev kan ikke afgoere om noten er SAND, kun om den
    /// baerer sin egen kontrol. Uden noegle (KURT_JEV_API_KEY / jev_api_key) sker intet.
    pub fn jev_review(&self, content: &str, project: &str) -> Vec<String> {
        let Some(jev) = jev_cfg() else { return Vec::new() };
        let names: Vec<String> = self.projects().ok()
            .and_then(|v| v.get("projects").and_then(Value::as_array).map(|a| a.iter().filter_map(|p| p.get("name").and_then(Value::as_str)).map(String::from).collect()))
            .unwrap_or_default();
        // 32k-loftet er state + laengste spoergsmaal; 20.000 tegn er rigeligt til at doemme en note.
        let uddrag: String = content.chars().take(20_000).collect();
        let body = json!({
            "model": jev.model,
            "state": { "note": uddrag, "projekt_opgivet": project },
            "questions": jev_review_questions(&names),
        });
        let resp = http::request(
            &self.client, "POST", &jev.url,
            &[("Authorization", &format!("Bearer {}", jev.key)), ("Content-Type", "application/json")],
            Some(body.to_string()), Some(Duration::from_secs(30)),
        );
        match resp {
            Ok(r) if (200..300).contains(&r.status) => serde_json::from_str::<Value>(&r.text)
                .map(|v| jev_review_parse(&v, project)).unwrap_or_default(),
            Ok(r) => vec![format!("Jev-gennemsyn sprang over: HTTP {} fra {}", r.status, jev.url)],
            Err(e) => vec![format!("Jev-gennemsyn sprang over: {e}")],
        }
    }
    /// Modsigelsestjek: findes der allerede noter om samme emne, og siger den nye
    /// noget andet? Det er det vaern der mangler mod raadnende noter -- den gamle
    /// bliver aldrig rettet, fordi ingen ser at den er blevet forkert.
    ///
    /// Soeger paa beskrivelsen (ellers foerste linje), tager op til 5 andre noter
    /// (chunk-tekst samlet pr. note), og stiller én Noul pr. gammel note i ÉT kald:
    /// state er den nye note plus de gamle; spoergsmaal `mod{i}` peger paa `gamle[i]`.
    /// Advarsel ved P >= 0,8. Aldrig blokering. Egen sti udelades (en opdatering
    /// modsiger naturligvis sin forrige udgave).
    pub fn jev_contradictions(&self, content: &str, project: &str, description: &str, own_path: &str) -> Vec<String> {
        let Some(jev) = jev_cfg() else { return Vec::new() };
        let q = if description.trim().is_empty() {
            content.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_start_matches('#').trim().to_string()
        } else { description.to_string() };
        if q.is_empty() { return Vec::new() }
        let Ok(found) = self.search(&q, Some(project), Some(12)) else { return Vec::new() };
        // Saml chunks pr. note, i soegeraekkefoelge, hoejst 5 noter og 2.000 tegn pr. note.
        let mut gamle: Vec<(String, String)> = Vec::new();
        for r in found.get("results").and_then(Value::as_array).cloned().unwrap_or_default() {
            let sti = r.pointer("/document/source_path").and_then(Value::as_str).unwrap_or("").to_string();
            let tekst = r.get("chunk_text").and_then(Value::as_str).unwrap_or("");
            if sti.is_empty() || sti == own_path { continue; }
            match gamle.iter_mut().find(|(s, _)| *s == sti) {
                Some((_, t)) => { if t.chars().count() < 2_000 { t.push('\n'); t.push_str(tekst); } }
                None => { if gamle.len() < 5 { gamle.push((sti, tekst.to_string())); } }
            }
        }
        if gamle.is_empty() { return Vec::new() }
        let ny: String = content.chars().take(6_000).collect();
        let body = json!({
            "model": jev.model,
            "state": { "ny": ny, "gamle": gamle.iter().map(|(s, t)| json!({ "sti": s, "tekst": t.chars().take(2_000).collect::<String>() })).collect::<Vec<_>>() },
            "questions": jev_contradiction_questions(gamle.len()),
        });
        let resp = http::request(
            &self.client, "POST", &jev.url,
            &[("Authorization", &format!("Bearer {}", jev.key)), ("Content-Type", "application/json")],
            Some(body.to_string()), Some(Duration::from_secs(30)),
        );
        match resp {
            Ok(r) if (200..300).contains(&r.status) => serde_json::from_str::<Value>(&r.text)
                .map(|v| jev_contradiction_parse(&v, &gamle.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>())).unwrap_or_default(),
            Ok(r) => vec![format!("Jev-modsigelsestjek sprang over: HTTP {}", r.status)],
            Err(e) => vec![format!("Jev-modsigelsestjek sprang over: {e}")],
        }
    }

    /// Foerste segment af stien skal svare til noget der allerede findes i korpus.
    /// Er der ingen dokumenter under praefikset, er noten efter al sandsynlighed
    /// uden for projektets scope og vil blive usynlig for soegningen.
    fn precheck_path(&self, path: &str) -> Result<Option<String>, String> {
        if path.len() > 4096 {
            return Ok(Some(format!("kurt: afvist — \"{path}\" er for lang (>4096 bytes).")));
        }
        match fang_path_scope::validate_relative_note_path(path.as_bytes()) {
            0 => Ok(None),
            1 => Ok(Some("kurt: afvist — stien er tom.".into())),
            2 => Ok(Some(format!("kurt: afvist — \"{path}\" skal vaere relativ (maa ikke starte med \"/\")."))),
            3 => Ok(Some(format!(
                "kurt: afvist — \"{path}\" skal vaere nestet (mindst ét \"/\"), relativt til KURT_WRITE_ROOT."
            ))),
            4 => Ok(Some(format!("kurt: afvist — \"{path}\" maa ikke indeholde \"..\"."))),
            5 => Ok(Some(format!("kurt: afvist — \"{path}\" indeholder ugyldige tegn (backslash/kontroltegn)."))),
            _ => Ok(Some(format!("kurt: afvist — \"{path}\" overstiger 512 bytes."))),
        }
    }

    /// Slaa noten op efter skrivning. Returnerer en advarselstekst hvis den ikke
    /// kan findes — praecis den fejlklasse der tidligere gav "skrevet, indekseret,
    /// uopdageligt".
    fn verify_retrievable(&self, path: &str, project: &str) -> Option<String> {
        let stem = PathBuf::from(path).file_stem()?.to_string_lossy().to_string();
        let found = self.search(&stem, Some(project), Some(20)).ok()?;
        let hit = found
            .get("results")?
            .as_array()?
            .iter()
            .any(|r| r.pointer("/document/source_path").and_then(Value::as_str) == Some(path));
        if hit {
            None
        } else {
            Some(format!(
                "WARNING: the note was written and indexed, but could not be found again by \
                 search in project \"{project}\". The path \"{path}\" is likely outside the \
                 project's registered scope. Use a path under a registered project \
                 (e.g. \"my-project/docs/...\")."
            ))
        }
    }
}

struct JevCfg { url: String, key: String, model: String }

/// Jev-opsaetning: env KURT_JEV_* (fallback TYPESAFE_API_KEY), ellers jev_* i kurt.toml.
/// Ingen noegle = gennemsynet er slaaet fra.
fn jev_cfg() -> Option<JevCfg> {
    let cfg = read_config();
    let env = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
    let key = env("KURT_JEV_API_KEY").or_else(|| env("TYPESAFE_API_KEY")).or_else(|| cfg_get(&cfg, "jev_api_key"))?;
    Some(JevCfg {
        url: env("KURT_JEV_URL").or_else(|| cfg_get(&cfg, "jev_url")).unwrap_or_else(|| "https://api.typesafe.ai/v1/systemone".into()),
        key,
        model: env("KURT_JEV_MODEL").or_else(|| cfg_get(&cfg, "jev_model")).unwrap_or_else(|| "jev-1.13.0".into()),
    })
}

/// Spoergsmaalene til Jev. Ordlyd er praecis med vilje: Jev laeser bogstaveligt.
pub fn jev_review_questions(projekter: &[String]) -> Value {
    let mut kandidater = serde_json::Map::new();
    for p in projekter {
        kandidater.insert(p.clone(), Value::Null);
    }
    kandidater.insert("ingen".into(), json!("Noten handler ikke om et af de naevnte projekter"));
    json!({
        "metode": { "type": "noul",
            "instructions": "Angiver `note` for sine tal og paastande HVORDAN og HVORNAAR de er fundet: en dato, en kilde (database, log, journal, git, maaling) og helst kommandoen eller forespoergslen, saa en laeser kan koere det igen?",
            "criteria": { "true": "Der staar fx 'maalt 2026-09-20 paa prod med SELECT ...', 'journalen viser ...', 'git log ...' ved paastandene.",
                          "false": "Tal og paastande staar uden dato, kilde eller metode, saa de kun kan tros paa." } },
        "tilstand": { "type": "noul",
            "instructions": "Paastaar `note` noget om et systems NUVAERENDE tilstand, som kan aendre sig over tid -- fx hvilken commit en branch staar paa, hvad der koerer lige nu, hvilken version der er deployet, hvem der har adgang -- formuleret som en varig sandhed uden dato eller gyldighedsperiode?",
            "criteria": { "true": "Fx 'main er db60f9f', 'containeren koerer 1.13', 'agenten har ingen noegle' uden 'pr. <dato>'.",
                          "false": "Tilstande er dateret ('pr. 2026-09-20 ...') eller noten indeholder kun maalinger, beslutninger og metode." } },
        "projekt": { "type": "choice",
            "instructions": "Hvilket af de registrerede projekter handler `note` om? `projekt_opgivet` er det kalderen selv skrev; doem ud fra indholdet, ikke det.",
            "criteria": kandidater }
    })
}

/// Én Noul pr. gammel note. Ordlyden skelner "siger noget andet" fra "siger noget nyt":
/// en tilfoejelse er ikke en modsigelse, og Jev laeser bogstaveligt.
pub fn jev_contradiction_questions(n: usize) -> Value {
    let mut q = serde_json::Map::new();
    for i in 0..n {
        q.insert(format!("mod{i}"), json!({
            "type": "noul",
            "instructions": format!("Paastaar `ny` noget om samme sag som `gamle[{i}].tekst`, men med et ANDET indhold -- et andet tal, en anden aarsag, en anden tilstand eller den modsatte konklusion -- saa de to ikke begge kan vaere rigtige samtidig?"),
            "criteria": {
                "true": "Samme sag, uforeneligt indhold. Fx gammel: 'main er 20 commits bagud'; ny: 'main var ikke bagud, min ref var foraeldet'.",
                "false": "Den nye note handler om noget andet, tilfoejer detaljer, eller er enig. En senere maaling af det samme med et andet tal er en modsigelse KUN hvis den nye note siger at den gamle var forkert."
            }
        }));
    }
    Value::Object(q)
}

pub fn jev_contradiction_parse(v: &Value, stier: &[String]) -> Vec<String> {
    let mut ud = Vec::new();
    for (i, sti) in stier.iter().enumerate() {
        if let Some(p) = v.pointer(&format!("/answers/mod{i}/noul")).and_then(Value::as_f64) {
            if p >= 0.8 {
                ud.push(format!("Jev: noten modsiger \"{sti}\" (P={p:.2}). Ret den gamle note, eller skriv i den at den er foraeldet og hvorfor -- ellers laeser den naeste begge og maa gaette."));
            }
        }
    }
    ud
}

/// Maps review answers to advisory warnings. Project mismatch threshold is 0.6.
pub fn jev_review_parse(v: &Value, project: &str) -> Vec<String> {
    let mut ud = Vec::new();
    let noul = |k: &str| v.pointer(&format!("/answers/{k}/noul")).and_then(Value::as_f64);
    if let Some(p) = noul("metode") {
        if p < 0.5 {
            ud.push(format!("Jev: noten angiver ikke hvordan/hvornaar dens tal er fundet (P(metode)={p:.2}). Tilfoej 'Maalt <dato> paa <kilde> med <kommando>' ved paastandene, saa en laeser kan koere dem igen."));
        }
    }
    if let Some(p) = noul("tilstand") {
        if p > 0.7 {
            ud.push(format!("Jev: noten paastaar en nuvaerende tilstand der kan aendre sig, uden dato (P={p:.2}). Datér den ('pr. <dato>') eller brug `kurt observe`, saa den faar en gyldighedsperiode i stedet for at ligne en varig sandhed."));
        }
    }
    let valg = v.pointer("/answers/projekt/choice").and_then(Value::as_str).unwrap_or("");
    let conf = v.pointer("/answers/projekt/confidence").and_then(Value::as_f64).unwrap_or(0.0);
    if !valg.is_empty() && valg != "ingen" && conf >= 0.6 && !valg.eq_ignore_ascii_case(project) {
        ud.push(format!("Jev: indholdet ligner projektet \"{valg}\" (confidence {conf:.2}), ikke \"{project}\". Tjek --project og stien."));
    }
    ud
}

/// Resolves the API key from env vars or `kurt.toml` (never hardcoded or container-exec'd).
fn resolve_admin_key(cfg: &[(String, String)]) -> Result<String, String> {
    for var in ["KURT_API_KEY", "AGENT_ADMIN_API_KEYS", "AGENT_API_KEYS"] {
        if let Ok(raw) = std::env::var(var) {
            if let Some(k) = raw.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
                return Ok(k.to_string());
            }
        }
    }
    for key in ["admin_key", "api_key"] {
        if let Some(v) = cfg_get(cfg, key).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            return Ok(v);
        }
    }
    if let Some(f) = cfg_get(cfg, "admin_key_file") {
        if let Ok(t) = std::fs::read_to_string(&f) {
            let t = t.trim();
            if !t.is_empty() {
                return Ok(t.to_string());
            }
        }
    }
    Err(format!(
        "kurt: missing API key. Set KURT_API_KEY (or AGENT_ADMIN_API_KEYS / AGENT_API_KEYS), \
         or configure admin_key / admin_key_file in {}.",
        resolve_config_path().display()
    ))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

#[cfg(test)]
mod jev_tests {
    use super::*;

    #[test]
    fn gennemsyn_advarer_om_manglende_metode_udateret_tilstand_og_forkert_projekt() {
        let q = jev_review_questions(&["web-app".into(), "docs-service".into()]);
        assert_eq!(q["projekt"]["criteria"].as_object().unwrap().len(), 3, "two projects + none");
        assert_eq!(q["metode"]["type"], "noul");

        let svar = json!({"answers": {
            "metode":   {"type": "noul", "noul": 0.12},
            "tilstand": {"type": "noul", "noul": 0.91},
            "projekt":  {"type": "choice", "choice": "docs-service", "confidence": 0.97}
        }});
        let w = jev_review_parse(&svar, "web-app");
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[0].contains("hvordan/hvornaar") && w[1].contains("gyldighedsperiode") && w[2].contains("docs-service"));

        let god = json!({"answers": {
            "metode":   {"type": "noul", "noul": 0.93},
            "tilstand": {"type": "noul", "noul": 0.08},
            "projekt":  {"type": "choice", "choice": "web-app", "confidence": 0.99}
        }});
        assert!(jev_review_parse(&god, "WEB-APP").is_empty(), "case-insensitive project match");
        let q = jev_contradiction_questions(2);
        assert!(q.get("mod0").is_some() && q.get("mod1").is_some() && q.get("mod2").is_none());
        let m = jev_contradiction_parse(&json!({"answers": {"mod0": {"noul": 0.93}, "mod1": {"noul": 0.35}}}), &["a/old.md".into(), "b/other.md".into()]);
        assert_eq!(m.len(), 1, "{m:?}");
        assert!(m[0].contains("a/old.md") && !m[0].contains("b/other.md"));
        let usikker = json!({"answers": {"projekt": {"type": "choice", "choice": "docs-service", "confidence": 0.4}}});
        assert!(jev_review_parse(&usikker, "web-app").is_empty());
    }
}
