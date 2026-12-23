use super::*;

    // Relative roots let the production walker run inside a temporary fixture
    // even when the checkout itself lives below an excluded worktree directory.
    struct WalkFixture(PathBuf);
    impl WalkFixture {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let root = PathBuf::from(format!(".mdindex-test-{}-{nonce}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn write(&self, relative: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "# Canonical documentation\n").unwrap();
        }
        fn list(&self, root: &Path) -> Vec<String> {
            let mut paths: Vec<String> = collect_md_files(
                &self.0.to_string_lossy(), &[root.to_string_lossy().into_owned()],
            ).iter().map(|entry| entry["path"].as_str().unwrap().to_owned()).collect();
            paths.sort();
            paths
        }
    }
    impl Drop for WalkFixture {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn listing_excludes_project_and_nested_agent_worktrees() {
        let fixture = WalkFixture::new();
        for relative in [
            "docs/canonical.md",
            ".claude/CLAUDE.md",
            ".claude/notes/context.md",
            ".claude/worktrees/agent/docs/duplicate.md",
            "project/.claude/worktrees/agent/docs/duplicate.md",
            "project/docs/kept.md",
        ] { fixture.write(relative); }

        let listed: Vec<String> = fixture
            .list(&fixture.0)
            .into_iter()
            .map(|p| {
                let norm = p.replace('\\', "/");
                let root = fixture.0.to_string_lossy().replace('\\', "/");
                norm.strip_prefix(&format!("{root}/")).unwrap_or(&norm).to_string()
            })
            .collect();
        assert_eq!(listed, vec!["docs/canonical.md", "project/docs/kept.md"]);
        let ingested = collect_ingest_md(&fixture.0.to_string_lossy());
        assert_eq!(ingested.len(), 2);
        assert!(ingested.iter().all(|path| !path.contains("worktrees")));
    }

    #[test]
    fn skip_abs_parses_env() {
        assert!(parse_skip_abs("").is_empty());
        assert!(parse_skip_abs("  ,  , ").is_empty());
        assert_eq!(
            parse_skip_abs("/a/b, /c/d/ ,,  /e/f  "),
            vec!["/a/b".to_string(), "/c/d".to_string(), "/e/f".to_string()],
        );
    }

    #[test]
    fn ingest_skip_dir_matches_prefix_not_substring() {
        let parsed = parse_skip_abs("/srv/clone-a,/srv/worktrees");
        assert!(parsed.iter().any(|s| s == "/srv/clone-a"));
        assert!(is_ingest_skip_dir("/srv/app/node_modules"));
        assert!(is_ingest_skip_dir("/srv/app/.claude/worktrees/sub"));
        assert!(!is_ingest_skip_dir("/srv/app/docs"));
    }

    #[test]
    fn listing_and_ingest_reject_worktree_as_explicit_root() {
        let fixture = WalkFixture::new();
        let relative = "project/.claude/worktrees/agent";
        fixture.write(&format!("{relative}/duplicate.md"));
        let root = fixture.0.join(relative);
        assert!(fixture.list(&root).is_empty());
        assert!(collect_ingest_md(&root.to_string_lossy()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn listing_does_not_follow_symlink_into_worktree() {
        let fixture = WalkFixture::new();
        fixture.write(".claude/worktrees/agent/duplicate.md");
        fixture.write("docs/canonical.md");
        std::os::unix::fs::symlink(".claude/worktrees/agent", fixture.0.join("linked-agent")).unwrap();
        assert_eq!(fixture.list(&fixture.0), vec!["docs/canonical.md"]);
    }

    #[test]
    fn frontmatter_json_array_tags() {
        let t = "---\ntitle: x\ntags: [\"auth\", \"sso\"]\n---\nbody";
        assert_eq!(parse_frontmatter_tags(t), vec!["auth", "sso"]);
    }
    #[test]
    fn frontmatter_yaml_list_tags() {
        let t = "---\ntags:\n  - auth\n  - \"sso\"\n---\n";
        assert_eq!(parse_frontmatter_tags(t), vec!["auth", "sso"]);
    }
    #[test]
    fn auto_tags_and_category() {
        assert!(auto_tags_from_path("my-project/auth/x.md").contains(&"auth".to_string()));
        assert_eq!(categorize_path("my-project/x.md"), "general");
        assert_eq!(categorize_path("ops/deploy.md"), "system");
    }
    #[test]
    fn lang_detect() {
        assert_eq!(detect_language("venlig hilsen"), "da");
        assert_eq!(detect_language("hello world"), "en");
    }
    #[test]
    fn headings_levels() {
        let h = extract_headings("# A\n## B\ntext\n#### D\n##### too deep");
        assert_eq!(h.len(), 3);
        assert_eq!(h[0]["level"], 1);
        assert_eq!(h[2]["level"], 4);
    }
    #[cfg(unix)]
    #[test]
    fn join_within_rejects_traversal() {
        assert!(join_within("/srv", "../etc/passwd").is_none());
        assert!(join_within("/", "/srv/x.md").is_some());
    }

    #[test]
    fn slugify_matches_node() {
        assert_eq!(slugify("Hello World!"), "hello-world");
        assert_eq!(slugify("  "), "note");
        assert_eq!(slugify("A_b.c"), "a-b-c");
    }
    #[test]
    fn ensure_within_blocks_traversal() {
        assert!(ensure_within("/srv/x", Path::new("/srv/x/docs/a.md")).is_some());
        assert!(ensure_within("/srv/x", Path::new("/srv/x/../y/a.md")).is_none());
        assert!(ensure_within("/srv/x", Path::new("/srv/x")).is_some());
    }
    #[test]
    fn frontmatter_split() {
        let (fm, body) = extract_frontmatter_block("---\ntitle: x\n---\n\nHello");
        assert!(fm.starts_with("---"));
        assert_eq!(body, "Hello");
    }
