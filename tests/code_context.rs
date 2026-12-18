use std::fs;
use std::path::PathBuf;

use gemlatch::guard::ExecutionGuard;
use gemlatch::local_request::RequestRole;
use gemlatch::tools::{AgentTools, McpServer};
use rmcp::model::{CallToolRequestParams, ServerResult};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    server: McpServer,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let server = McpServer::new(
            AgentTools::new(&root, allowlist).unwrap(),
            ExecutionGuard::new(),
        );
        Self {
            _temp: temp,
            root,
            server,
        }
    }

    async fn request(&self, args: &Value) -> Value {
        let reply = self
            .server
            .guarded_call_as(
                CallToolRequestParams::new("code_context")
                    .with_arguments(args.as_object().unwrap().clone()),
                CancellationToken::new(),
                RequestRole::LocalHost,
            )
            .await
            .unwrap();
        serde_json::to_value(ServerResult::from(reply)).unwrap()
    }

    async fn context(&self, args: &Value) -> Value {
        let reply = self.request(args).await;
        assert_ne!(reply["isError"], true, "{reply}");
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(text.len() <= args["max_bytes"].as_u64().unwrap_or(24 * 1024) as usize);
        let result = reply["structuredContent"].clone();
        assert_eq!(result, serde_json::from_str::<Value>(text).unwrap());
        assert_eq!(result["schema_version"], 1, "{result}");
        result
    }

    fn git(&self, args: &[&str]) {
        let result = gemlatch::process::background_git()
            .current_dir(&self.root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

fn has_reason(page: &Value, reason: &str) -> bool {
    page["omitted"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["reason"] == reason)
}

#[tokio::test]
async fn paginated_matches_return_all_65_without_gaps() {
    let fixture = Fixture::new();
    let text = (1..=65)
        .map(|n| format!("needle {n:02}\n"))
        .collect::<String>();
    fs::write(fixture.root.join("needle.txt"), text).unwrap();
    let mut args = json!({
        "patterns": ["needle"], "paths": ["needle.txt"],
        "include": ["matches"], "max_bytes": 1500
    });
    let mut lines = Vec::new();
    let mut pages = 0;
    loop {
        let page = fixture.context(&args).await;
        pages += 1;
        assert!(pages < 20, "{page}");
        lines.extend(page["sections"].as_array().unwrap().iter().map(|section| {
            assert_eq!(section["kind"], "match", "{section}");
            section["line"].as_u64().unwrap()
        }));
        if let Some(cursor) = page["next_cursor"].as_str() {
            assert_eq!(page["truncated"], true, "{page}");
            assert!(has_reason(&page, "budget"), "{page}");
            args["cursor"] = json!(cursor);
        } else {
            assert_eq!(page["truncated"], false, "{page}");
            assert_eq!(page["omitted"], json!([]), "{page}");
            break;
        }
    }
    assert!(pages > 1);
    assert_eq!(lines, (1..=65).collect::<Vec<_>>());
}

#[tokio::test]
async fn search_limit_is_disclosed_and_narrowing_finds_symbol() {
    let fixture = Fixture::new();
    for index in 0..260 {
        let text = if index == 259 {
            "fn wanted_tail() {}\n"
        } else {
            "fn filler() {}\n"
        };
        fs::write(fixture.root.join(format!("file{index:03}.rs")), text).unwrap();
    }
    let mut args = json!({"symbols": ["wanted_tail"], "include": ["symbols"]});
    let broad = fixture.context(&args).await;
    assert_eq!(broad["sections"], json!([]), "{broad}");
    assert_eq!(broad["truncated"], true, "{broad}");
    assert!(broad["next_cursor"].is_null(), "{broad}");
    assert!(has_reason(&broad, "scan_limit"), "{broad}");

    args["paths"] = json!(["file259.rs"]);
    let narrow = fixture.context(&args).await;
    assert_eq!(narrow["sections"][0]["name"], "wanted_tail", "{narrow}");
    assert_eq!(narrow["truncated"], false, "{narrow}");
}

#[tokio::test]
async fn line_ranges_scope_matches_symbols_and_fragments() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("lines.rs"),
        "fn needle_first() {}\nfn needle_second() {}\nfn needle_third() {}\n",
    )
    .unwrap();
    let mut args = json!({
        "patterns": ["needle"], "paths": ["lines.rs:2-2"],
        "include": ["symbols", "matches", "fragments"]
    });
    let result = fixture.context(&args).await;
    let sections = result["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 3, "{result}");
    for section in sections {
        assert!(
            section["text"].as_str().unwrap().contains("needle_second"),
            "{section}"
        );
        if section["kind"] == "match" {
            assert_eq!(section["line"], 2);
        } else {
            assert_eq!(section["start_line"], 2);
            assert_eq!(section["end_line"], 2);
        }
    }

    args["paths"] = json!(["lines.rs:1-1", "lines.rs:3-3", "lines.rs:3-3"]);
    args["include"] = json!(["matches"]);
    let union = fixture.context(&args).await;
    let lines = union["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines, [1, 3], "{union}");
}

#[tokio::test]
async fn already_dirty_workspace_edit_invalidates_cursor_even_when_matches_are_unchanged() {
    let fixture = Fixture::new();
    fixture.git(&["init", "-q"]);
    let file = fixture.root.join("tracked.txt");
    let original = (1..=12)
        .map(|n| format!("needle {n:02}\n"))
        .collect::<String>();
    fs::write(&file, &original).unwrap();
    fixture.git(&["add", "--", "tracked.txt"]);
    fixture.git(&[
        "-c",
        "user.name=GemLatch Test",
        "-c",
        "user.email=gemlatch-test@example.invalid",
        "-c",
        "core.hooksPath=.git/no-hooks",
        "commit",
        "--quiet",
        "--no-gpg-sign",
        "-m",
        "test fixture",
    ]);
    let clean = fixture.context(&json!({"include": ["workspace"]})).await;
    assert_eq!(clean["workspace"]["git_available"], true);
    assert_eq!(clean["workspace"]["dirty"], false);
    let head = clean["workspace"]["base_head"].as_str().unwrap();
    assert!(matches!(head.len(), 40 | 64), "{head}");
    let mut args = json!({
        "patterns": ["needle"], "paths": ["tracked.txt"],
        "include": ["matches"], "max_bytes": 900
    });
    fs::write(&file, format!("{original}outside the match set\n")).unwrap();
    let first = fixture.context(&args).await;
    assert_eq!(first["workspace"]["dirty"], true);
    assert_eq!(first["workspace"]["base_head"], head);
    args["cursor"] = first["next_cursor"].clone();
    assert!(args["cursor"].is_string());
    let stable = fixture.context(&args).await;
    assert_ne!(first["sections"][0]["line"], stable["sections"][0]["line"]);

    // No new match, no match has moved, and Git remains dirty.
    fs::write(&file, format!("{original}a different unselected line\n")).unwrap();
    let stale = fixture.request(&args).await;
    assert_eq!(stale["isError"], true, "{stale}");
    assert!(
        stale["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("restart without a cursor"),
        "{stale}"
    );

    args.as_object_mut().unwrap().remove("cursor");
    let fresh = fixture.context(&args).await;
    assert_eq!(fresh["workspace"]["dirty"], true);
    assert_eq!(first["sections"], fresh["sections"], "{fresh}");
    assert_ne!(first["next_cursor"], fresh["next_cursor"], "{fresh}");

    // Adding a matching row ahead of an existing page cannot cause a repeat
    // at the next offset in the previously issued cursor.
    args["cursor"] = fresh["next_cursor"].clone();
    fs::write(
        &file,
        format!("needle inserted\n{original}a different unselected line\n"),
    )
    .unwrap();
    let shifted = fixture.request(&args).await;
    assert_eq!(shifted["isError"], true, "{shifted}");
    assert!(
        shifted["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("restart without a cursor"),
        "{shifted}"
    );
}

#[tokio::test]
async fn match_collection_limit_and_page_budget_are_independently_reported() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("many.txt"), "needle\n".repeat(513)).unwrap();
    let result = fixture
        .context(&json!({
            "patterns": ["needle"], "paths": ["many.txt"],
            "include": ["matches"], "max_bytes": 1024
        }))
        .await;
    assert_eq!(result["truncated"], true, "{result}");
    assert!(result["next_cursor"].is_string(), "{result}");
    assert!(has_reason(&result, "match_limit"), "{result}");
    assert!(has_reason(&result, "budget"), "{result}");
}

#[tokio::test]
async fn regression_explicit_fragment_201() {
    let f = Fixture::new();
    fs::write(
        f.root.join("short.txt"),
        format!("{}LAST_LINE_201\n", "x\n".repeat(200)),
    )
    .unwrap();
    let page = f
        .context(&json!({"paths":["short.txt"],"include":["fragments"], "max_bytes":24576}))
        .await;
    let extra = f
        .context(&json!({"paths":["short.txt:201-201"],"include":["fragments"]}))
        .await;
    assert_eq!(extra["sections"][0]["text"], "LAST_LINE_201");
    assert!(has_reason(&page, "fragment_limit"));
    assert_eq!(page["truncated"], true);
}

#[tokio::test]
async fn regression_qualified_rust_method() {
    let f = Fixture::new();
    fs::write(f.root.join("svc.rs"), "struct A;\nimpl A {\n fn run() -> u8 { 11 }\n}\nstruct B;\nimpl B {\n fn run() -> u8 { 22 }\n}\n").unwrap();
    let page = f
        .context(&json!({"paths":["svc.rs#B::run"],"include":["symbols","fragments"]}))
        .await;
    assert_eq!(page["sections"][0]["name"], "B::run");
    for (name, reason) in [
        ("run", "symbol_ambiguous"),
        ("Missing::run", "symbol_not_found"),
    ] {
        let item = f
            .context(&json!({"paths":[format!("svc.rs#{name}")],"include":["fragments"]}))
            .await;
        assert!(has_reason(&item, reason));
        assert_eq!(item["sections"], json!([]));
    }
    assert!(
        page["sections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == "fragment" && s["start_line"] == 7),
        "expected B::run implementation"
    );
}

#[tokio::test]
async fn regression_path_symbol_pairing() {
    let f = Fixture::new();
    for file in ["a.rs", "b.rs"] {
        fs::write(f.root.join(file), "pub fn green() {}\npub fn red() {}\n").unwrap();
    }
    let page = f
        .context(&json!({"paths":["a.rs#red","b.rs#green"],"include":["symbols"]}))
        .await;
    let pairs = page["sections"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["kind"] == "symbol")
        .map(|v| json!([v["path"], v["name"]]))
        .collect::<Vec<_>>();
    assert_eq!(pairs, [json!(["a.rs", "red"]), json!(["b.rs", "green"])]);
}

#[tokio::test]
async fn regression_unicode_full_pagination() {
    let f = Fixture::new();
    fs::write(
        f.root.join("numbers.txt"),
        (1..=137)
            .map(|i| format!("检索 中文 🦀 {i}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let mut args = json!({"patterns":["检索"],"paths":["numbers.txt:2-80","numbers.txt:65-137"],"include":["matches"],"max_bytes":1024});
    let mut hits = Vec::new();
    for _ in 0..140 {
        let page = f.context(&args).await;
        for row in page["sections"].as_array().unwrap() {
            hits.push(row["line"].as_u64().unwrap());
        }
        if page["next_cursor"].is_null() {
            assert_eq!(page["truncated"], false);
            break;
        }
        args["cursor"] = page["next_cursor"].clone();
    }
    assert_eq!(hits, (2..=137).collect::<Vec<_>>());
}

#[tokio::test]
async fn regression_worker_qualified_rust_method() {
    use gemlatch::task_bus::{SubmitTaskRequest, TaskBus};
    use gemlatch::tools::GetPendingTaskArgs;
    let f = Fixture::new();
    fs::write(f.root.join("svc.rs"), "struct A;\nimpl A {\n fn run() -> u8 { 11 }\n}\nstruct B;\nimpl B {\n fn run() -> u8 { 22 }\n}\n").unwrap();
    let bus = std::sync::Arc::new(TaskBus::load(&f.root).unwrap());
    let core = AgentTools::new(&f.root, f._temp.path().join("allowlist.toml"))
        .unwrap()
        .with_task_bus(bus.clone());
    let req: SubmitTaskRequest = serde_json::from_value(
        json!({"prompt":"Check method B::run","context_files":["svc.rs#B::run"]}),
    )
    .unwrap();
    let task = bus.submit_task(req).unwrap();
    let raw = core.get_pending_task(GetPendingTaskArgs {
        task_id: Some(task.task_id),
    });
    let value: Value = serde_json::from_str(&raw).unwrap();
    let s = &value["context"][0];
    assert_eq!(s["start_line"], 7);
}

#[tokio::test]
async fn regression_range_fragment_201_control() {
    let f = Fixture::new();
    fs::write(
        f.root.join("short.txt"),
        format!("{}LAST_LINE_201\n", "x\n".repeat(200)),
    )
    .unwrap();
    let page = f
        .context(&json!({"paths":["short.txt:1-201"],"include":["fragments"],"max_bytes":24576}))
        .await;
    assert_eq!(page["sections"][0]["end_line"], 201);
    assert_eq!(page["truncated"], false);
    assert!(
        page["sections"][0]["text"]
            .as_str()
            .unwrap()
            .contains("LAST_LINE_201")
    );
}

#[tokio::test]
async fn regression_match_limit_remains_visible() {
    let f = Fixture::new();
    fs::write(f.root.join("numbers.txt"), "LOOKUP\n".repeat(550)).unwrap();
    let mut args = json!({"patterns":["LOOKUP"],"paths":["numbers.txt"],"include":["matches"],"max_bytes":16000});
    let mut lines = Vec::new();
    for _ in 0..12 {
        let page = f.context(&args).await;
        assert_eq!(page["truncated"], true);
        assert!(
            page["omitted"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["reason"] == "match_limit")
        );
        for row in page["sections"].as_array().unwrap() {
            lines.push(row["line"].as_u64().unwrap());
        }
        if page["next_cursor"].is_null() {
            break;
        }
        args["cursor"] = page["next_cursor"].clone();
    }
    assert_eq!(lines, (1..=512).collect::<Vec<_>>());
}
