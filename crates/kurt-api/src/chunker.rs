// Port of deployed api/knowledge/chunker.js — heading-aware markdown chunking
// + language/category/tag detection. Byte-compatible with the Node output so
// re-ingested documents produce identical chunks/tsvector rows.

pub const MAX_CHARS: usize = 1800;
pub const OVERLAP: usize = 200;

pub struct Chunk {
    pub heading_path: String,
    pub chunk_text: String,
    pub chunk_index: i32,
}

struct Section {
    title: String,
    heading_level: usize, // 0 = the implicit "Top" section
    heading_path: Vec<String>,
    body: Vec<String>,
}

fn split_by_headings(content: &str) -> Vec<Section> {
    // lines: content.split(/\r?\n/)
    let lines: Vec<&str> = content.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let mut sections: Vec<Section> = Vec::new();
    let mut current = Section { title: "Top".into(), heading_level: 0, heading_path: Vec::new(), body: Vec::new() };

    for line in lines {
        // /^(#{1,3})\s+(.*)/
        let heading = parse_heading(line);
        if let Some((level, title)) = heading {
            if !current.body.is_empty() || !current.heading_path.is_empty() {
                sections.push(current);
            }
            // Build heading path from prior sections with a shallower level.
            let mut path: Vec<String> = Vec::new();
            for prev in &sections {
                if prev.heading_level != 0 && prev.heading_level < level {
                    path.push(prev.title.clone());
                }
            }
            path.push(title.clone());
            current = Section { title, heading_level: level, heading_path: path, body: Vec::new() };
        } else {
            current.body.push(line.to_string());
        }
    }
    if !current.body.is_empty() || !current.heading_path.is_empty() {
        sections.push(current);
    }
    sections
}

fn parse_heading(line: &str) -> Option<(usize, String)> {
    let bytes = line.as_bytes();
    let mut hashes = 0usize;
    while hashes < bytes.len() && bytes[hashes] == b'#' {
        hashes += 1;
    }
    if hashes < 1 || hashes > 3 || hashes >= bytes.len() {
        return None;
    }
    // require at least one whitespace (\s+) after the hashes
    let rest = &line[hashes..];
    let trimmed = rest.trim_start_matches([' ', '\t']);
    if trimmed.len() == rest.len() {
        return None; // no whitespace separator
    }
    Some((hashes, trimmed.trim().to_string()))
}

fn chunk_text(text: &str) -> Vec<String> {
    // Operates on char indices to mirror JS string .slice semantics closely for
    // ASCII/BMP; markdown here is UTF-8 text. Use char vec for correctness.
    let chars: Vec<char> = text.chars().collect();
    let mut chunks = Vec::new();
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let end = (i + MAX_CHARS).min(n);
        let slice: String = chars[i..end].iter().collect();
        chunks.push(slice);
        if end == n {
            break;
        }
        i = (end - OVERLAP).max(i + 1);
    }
    chunks
}

pub fn chunk_markdown(content: &str) -> Vec<Chunk> {
    let sections = split_by_headings(content);
    let mut all = Vec::new();
    let mut global_index: i32 = 0;
    for sec in &sections {
        let joined = sec.body.join("\n");
        let body = joined.trim();
        let body = if body.is_empty() { sec.title.as_str() } else { body };
        if body.is_empty() {
            continue;
        }
        let heading_path = if !sec.heading_path.is_empty() {
            sec.heading_path.join(" > ")
        } else {
            sec.title.clone()
        };
        for c in chunk_text(body) {
            let text = c.trim();
            if text.is_empty() {
                continue;
            }
            all.push(Chunk { heading_path: heading_path.clone(), chunk_text: text.to_string(), chunk_index: global_index });
            global_index += 1;
        }
    }
    all
}

pub fn detect_language(text: &str) -> &'static str {
    let s = text.to_lowercase();
    if s.contains(['æ', 'ø', 'å'])
        || regex_word_da(&s)
    {
        return "da";
    }
    if s.chars().any(|c| ('а'..='я').contains(&c) || c == 'ё') {
        return "ru";
    }
    if s.chars().any(|c| ('\u{4e00}'..='\u{9faf}').contains(&c)) {
        return "zh";
    }
    if s.chars().any(|c| ('\u{3041}'..='\u{309f}').contains(&c) || ('\u{30a0}'..='\u{30ff}').contains(&c)) {
        return "ja";
    }
    if s.chars().any(|c| ('가'..='힣').contains(&c)) {
        return "ko";
    }
    if s.chars().any(|c| ('\u{0621}'..='\u{064a}').contains(&c)) {
        return "ar";
    }
    "en"
}

// \b(ikke|eller|også|denne| være|have|blive)\b — note the literal leading space
// before "være" in the Node source is preserved.
fn regex_word_da(s: &str) -> bool {
    for w in ["ikke", "eller", "også", "denne", "have", "blive"] {
        if contains_word(s, w) {
            return true;
        }
    }
    // " være" is matched as a substring in Node because of the leading space
    // inside the alternation (it is not a \b-bounded token on the left).
    if s.contains(" være") {
        // right boundary \b: next char must be non-word
        if let Some(idx) = s.find(" være") {
            let after = &s[idx + " være".len()..];
            match after.chars().next() {
                Some(c) if c.is_alphanumeric() || c == '_' => {}
                _ => return true,
            }
        }
    }
    false
}

fn contains_word(s: &str, w: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = s[start..].find(w) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_word_char(s[..abs].chars().last().unwrap());
        let after_idx = abs + w.len();
        let after_ok = after_idx >= s.len() || !is_word_char(s[after_idx..].chars().next().unwrap());
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub fn detect_category(source_path: &str) -> &'static str {
    let lower = source_path.to_lowercase();
    if lower.starts_with("products/")
        || lower.starts_with("frontend/")
        || lower.contains("buyer")
    {
        return "frontend";
    }
    if lower.starts_with("auth-service/")
        || lower.starts_with("ops/")
        || lower.starts_with("ci/")
        || lower.contains("security")
        || lower.contains("deployment")
        || lower.contains("migration")
        || lower.contains("testing")
        || lower.contains("status")
    {
        return "system";
    }
    if lower.starts_with("shared-modules/") || lower.starts_with("shared-assets/") || lower.contains("shared") {
        return "mid";
    }
    "general"
}

pub fn extract_tags(source_path: &str, content: &str) -> Vec<String> {
    let l = source_path.to_lowercase();
    let t = content.to_lowercase();
    // Preserve insertion order (Set in JS keeps insertion order).
    let mut tags: Vec<String> = Vec::new();
    let mut add = |tags: &mut Vec<String>, tag: &str| {
        if !tags.iter().any(|x| x == tag) {
            tags.push(tag.to_string());
        }
    };
    if l.contains("auth") || t.contains("sso") || t.contains("oidc") { add(&mut tags, "auth"); }
    if l.contains("sso") || t.contains("oidc") { add(&mut tags, "sso"); }
    if l.contains("passkey") { add(&mut tags, "passkey"); }
    if l.contains("paypal") { add(&mut tags, "paypal"); }
    if l.contains("ticket") || t.contains("helpdesk") { add(&mut tags, "ticketing"); }
    if l.contains("smtp") || l.contains("imap") || l.contains("email") { add(&mut tags, "email"); }
    if l.contains("finance") { add(&mut tags, "finance"); }
    if l.contains("dashboard") { add(&mut tags, "dashboard"); }
    if l.contains("system") || l.contains("admin") { add(&mut tags, "system"); }
    if l.contains("docker") || l.contains("container") { add(&mut tags, "docker"); }
    if l.contains("api") || l.contains("endpoint") { add(&mut tags, "api"); }
    if l.contains("agent") { add(&mut tags, "agent"); }
    if l.contains("database") || l.contains("postgres") { add(&mut tags, "database"); }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_simple_headings() {
        let md = "# A\nbody a\n## B\nbody b";
        let chunks = chunk_markdown(md);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].heading_path, "A");
        assert_eq!(chunks[0].chunk_index, 0);
        assert_eq!(chunks[1].heading_path, "A > B");
        assert_eq!(chunks[1].chunk_index, 1);
    }

    #[test]
    fn heading_only_note_indexes_title() {
        let md = "# JustHeading";
        let chunks = chunk_markdown(md);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].chunk_text, "JustHeading");
    }

    #[test]
    fn overlap_produces_multiple_chunks() {
        let body: String = "x".repeat(4000);
        let md = format!("# H\n{body}");
        let chunks = chunk_markdown(&md);
        assert!(chunks.len() >= 3, "expected multiple overlapping chunks, got {}", chunks.len());
        assert!(chunks[0].chunk_text.chars().count() <= MAX_CHARS);
    }

    #[test]
    fn lang_da_and_en() {
        assert_eq!(detect_language("dette er ikke en test"), "da");
        assert_eq!(detect_language("this is a plain english note"), "en");
        assert_eq!(detect_language("blåbær og grød"), "da");
    }

    #[test]
    fn category_and_tags() {
        assert_eq!(detect_category("my-project/infra/foo.md"), "general");
        assert_eq!(detect_category("ops/deploy.md"), "system");
        let tags = extract_tags("auth-service/sso.md", "uses oidc");
        assert!(tags.contains(&"auth".to_string()));
        assert!(tags.contains(&"sso".to_string()));
    }

    #[test]
    fn not_a_heading_without_space() {
        // "#nospace" is not a heading (requires \s+)
        let chunks = chunk_markdown("#nospace here");
        assert_eq!(chunks[0].heading_path, "Top");
    }
}
