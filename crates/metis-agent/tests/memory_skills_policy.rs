//! Integration tests for Memory & Skills policy, write guards, and audits.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use metis_agent::builtin_tools::{
    builtin_tools_with_secrets, is_memory_index_path_real, is_memory_path_real, is_protected_path,
    is_skill_path_real, is_soul_path_real,
};
use metis_agent::contracts::{AccessMode, AppPaths, ToolPolicyDecision};
use metis_agent::{
    MetisToolPolicy, TargetScope, ToolInvocation, ToolPolicy, command_touches_protected_path,
};
use metis_core::memory::{MemoryActor, MemoryStore};
use serde_json::{Value, json};
use yoagent::{AgentTool, Content, StopReason, ToolContext, ToolError, ToolResult};

struct TestEnv {
    _root: tempfile::TempDir,
    paths: AppPaths,
    shared_skills_dir: PathBuf,
    external_dir: PathBuf,
}

fn test_env() -> TestEnv {
    let root = tempfile::tempdir().expect("tempdir");
    let paths = AppPaths::from_home(root.path().join(".metis"));
    paths.ensure_directories().expect("dirs");
    let shared_skills_dir = root.path().join(".agents").join("skills");
    std::fs::create_dir_all(&shared_skills_dir).expect("shared skills dir");
    let external_dir = root.path().join("external");
    std::fs::create_dir_all(&external_dir).expect("external dir");
    TestEnv {
        _root: root,
        paths,
        shared_skills_dir,
        external_dir,
    }
}

fn restricted_policy(env: &TestEnv) -> MetisToolPolicy {
    MetisToolPolicy::new(env.paths.clone())
        .with_shared_skills_dir(Some(env.shared_skills_dir.clone()))
}

fn full_access_policy(env: &TestEnv) -> MetisToolPolicy {
    restricted_policy(env).with_initial_access_mode(AccessMode::FullAccess)
}

fn decide(policy: &MetisToolPolicy, tool: &str, args: Value) -> ToolPolicyDecision {
    policy.decide(&ToolInvocation {
        server_name: "builtin".to_string(),
        tool_name: format!("builtin__{tool}"),
        stop_reason: StopReason::ToolUse,
        parsed_args: args,
        target_scope: TargetScope::Unknown("test".to_string()),
    })
}

fn tools(paths: &AppPaths, secrets: Vec<String>) -> Vec<Arc<dyn AgentTool>> {
    builtin_tools_with_secrets(paths, Arc::new(RwLock::new(secrets)))
}

fn tool_by_name<'a>(tools: &'a [Arc<dyn AgentTool>], name: &str) -> &'a Arc<dyn AgentTool> {
    tools
        .iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("tool {name} not found"))
}

fn ctx(tool: &str) -> ToolContext {
    ToolContext::new("call-1", tool)
}

fn write_args(path: &Path, content: &str) -> Value {
    json!({"path": path.to_string_lossy(), "content": content})
}

fn edit_args(path: &Path, old_text: &str, new_text: &str) -> Value {
    json!({
        "path": path.to_string_lossy(),
        "old_text": old_text,
        "new_text": new_text,
    })
}

fn result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>()
}

fn failed_message(error: ToolError) -> String {
    match error {
        ToolError::Failed(message) => message,
        other => panic!("expected ToolError::Failed, got {other:?}"),
    }
}

#[cfg(unix)]
fn create_dir_link(source: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(source, link).is_ok()
}

#[cfg(windows)]
fn create_dir_link(source: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_dir(source, link).is_ok()
}

#[cfg(not(any(unix, windows)))]
fn create_dir_link(_source: &Path, _link: &Path) -> bool {
    false
}

#[tokio::test]
async fn restricted_read_allows_memory_skills_shared_skills_and_symlinked_skills() {
    let env = test_env();

    let metis_skill_dir = env.paths.skills_dir().join("demo");
    std::fs::create_dir_all(&metis_skill_dir).unwrap();
    let metis_skill_file = metis_skill_dir.join("SKILL.md");
    std::fs::write(&metis_skill_file, "# Demo\nMETIS_SKILL_MARKER\n").unwrap();

    let shared_skill_dir = env.shared_skills_dir.join("shared-demo");
    std::fs::create_dir_all(&shared_skill_dir).unwrap();
    let shared_skill_file = shared_skill_dir.join("SKILL.md");
    std::fs::write(&shared_skill_file, "# Shared\nSHARED_SKILL_MARKER\n").unwrap();

    let policy = restricted_policy(&env);
    let read = tool_by_name(&tools(&env.paths, Vec::new()), "builtin__read_file").clone();

    for (path, marker) in [
        (&metis_skill_file, "METIS_SKILL_MARKER"),
        (&shared_skill_file, "SHARED_SKILL_MARKER"),
    ] {
        assert!(!is_protected_path(&env.paths, path));
        assert!(is_skill_path_real(
            &env.paths,
            path,
            Some(&env.shared_skills_dir)
        ));
        assert_eq!(
            decide(
                &policy,
                "read_file",
                json!({"path": path.to_string_lossy()})
            ),
            ToolPolicyDecision::Allow
        );
        let result = read
            .execute(
                json!({"path": path.to_string_lossy()}),
                ctx("builtin__read_file"),
            )
            .await
            .expect("read skill file");
        assert!(
            result_text(&result).contains(marker),
            "missing marker {marker}"
        );
    }

    let external_skill = env.external_dir.join("linked-skill-source");
    std::fs::create_dir_all(&external_skill).unwrap();
    std::fs::write(
        external_skill.join("SKILL.md"),
        "# Linked\nLINKED_SKILL_MARKER\n",
    )
    .unwrap();
    let linked_skill_dir = env.paths.skills_dir().join("linked-demo");
    if create_dir_link(&external_skill, &linked_skill_dir) {
        let linked_skill_file = linked_skill_dir.join("SKILL.md");
        assert!(
            !is_protected_path(&env.paths, &linked_skill_file),
            "symlinked skill dir outside home must not be protected"
        );
        assert!(is_skill_path_real(
            &env.paths,
            &linked_skill_file,
            Some(&env.shared_skills_dir)
        ));
        assert_eq!(
            decide(
                &policy,
                "read_file",
                json!({"path": linked_skill_file.to_string_lossy()})
            ),
            ToolPolicyDecision::Allow
        );
        let result = read
            .execute(
                json!({"path": linked_skill_file.to_string_lossy()}),
                ctx("builtin__read_file"),
            )
            .await
            .expect("read linked skill file");
        assert!(result_text(&result).contains("LINKED_SKILL_MARKER"));
        assert!(matches!(
            decide(&policy, "write_file", write_args(&linked_skill_file, "x")),
            ToolPolicyDecision::RequireApproval { .. }
        ));
    }
}

#[tokio::test]
async fn restricted_memory_writes_and_edits_succeed_and_audit_index_changes() {
    let env = test_env();
    let policy = restricted_policy(&env);
    let tools = tools(&env.paths, Vec::new());
    let write = tool_by_name(&tools, "builtin__write_file");
    let edit = tool_by_name(&tools, "builtin__edit_file");

    let memory_index = env.paths.memory_index_path();
    assert!(is_memory_path_real(&env.paths, &memory_index));
    assert!(is_memory_index_path_real(&env.paths, &memory_index));

    let initial = "# Memory\n\n- 2026-01-01 first fact\n- 2026-01-02 second fact\n";
    assert_eq!(
        decide(&policy, "write_file", write_args(&memory_index, initial)),
        ToolPolicyDecision::Allow
    );
    write
        .execute(
            write_args(&memory_index, initial),
            ctx("builtin__write_file"),
        )
        .await
        .expect("write MEMORY.md");
    assert_eq!(std::fs::read_to_string(&memory_index).unwrap(), initial);

    let store = MemoryStore::new(env.paths.clone());
    let history = store.history(10);
    assert_eq!(history.len(), 1, "index write must be audited");
    assert_eq!(history[0].actor, MemoryActor::Agent);
    assert!(history[0].undoable);
    assert_eq!(history[0].before_content, "");
    assert!(history[0].after_content.contains("first fact"));

    let topic = env.paths.memory_dir().join("topic.md");
    let topic_content = "# Topic\n\nLonger notes.\n";
    assert!(is_memory_path_real(&env.paths, &topic));
    assert!(!is_memory_index_path_real(&env.paths, &topic));
    assert_eq!(
        decide(&policy, "write_file", write_args(&topic, topic_content)),
        ToolPolicyDecision::Allow
    );
    write
        .execute(
            write_args(&topic, topic_content),
            ctx("builtin__write_file"),
        )
        .await
        .expect("write memory topic");
    assert_eq!(std::fs::read_to_string(&topic).unwrap(), topic_content);

    assert_eq!(
        decide(
            &policy,
            "edit_file",
            edit_args(&topic, "Longer notes.", "Updated notes.")
        ),
        ToolPolicyDecision::Allow
    );
    edit.execute(
        edit_args(&topic, "Longer notes.", "Updated notes."),
        ctx("builtin__edit_file"),
    )
    .await
    .expect("edit memory topic");
    assert_eq!(
        std::fs::read_to_string(&topic).unwrap(),
        "# Topic\n\nUpdated notes.\n"
    );
    assert_eq!(
        store.history(10).len(),
        1,
        "topic edits do not create index audit entries"
    );

    assert_eq!(
        decide(
            &policy,
            "edit_file",
            edit_args(
                &memory_index,
                "- 2026-01-02 second fact",
                "- 2026-01-02 second fact\n- 2026-01-03 third fact"
            )
        ),
        ToolPolicyDecision::Allow
    );
    edit.execute(
        edit_args(
            &memory_index,
            "- 2026-01-02 second fact",
            "- 2026-01-02 second fact\n- 2026-01-03 third fact",
        ),
        ctx("builtin__edit_file"),
    )
    .await
    .expect("edit MEMORY.md");
    assert!(
        std::fs::read_to_string(&memory_index)
            .unwrap()
            .contains("third fact")
    );
    let history = store.history(10);
    assert_eq!(history.len(), 2, "index edit must be audited");
    assert_eq!(history[0].actor, MemoryActor::Agent);
    assert!(history[0].undoable);
    assert!(history[0].after_content.contains("third fact"));
}

#[tokio::test]
async fn secret_guard_blocks_openai_keys_and_injected_secrets() {
    let env = test_env();
    let injected = "injected-secret-value-123456";
    let tools = tools(&env.paths, vec![injected.to_string()]);
    let write = tool_by_name(&tools, "builtin__write_file");
    let edit = tool_by_name(&tools, "builtin__edit_file");
    let openai_key = "sk-proj-abcdefghijklmnopqrstuvwxyz1234567890";

    let memory_index = env.paths.memory_index_path();
    let topic = env.paths.memory_dir().join("topic.md");
    std::fs::create_dir_all(env.paths.memory_dir()).unwrap();

    for target in [&memory_index, &topic] {
        let before = std::fs::read_to_string(target).ok();
        for (label, secret) in [("openai key", openai_key), ("injected secret", injected)] {
            let content = format!("# Memory\n\n- 2026-01-01 {secret}\n");
            let err = write
                .execute(write_args(target, &content), ctx("builtin__write_file"))
                .await
                .expect_err(label);
            let message = failed_message(err);
            assert!(
                message.contains("refusing to write secret to memory"),
                "{label}: {message}"
            );
            assert!(
                !message.contains(secret),
                "secret echoed in error: {message}"
            );
            assert_eq!(std::fs::read_to_string(target).ok(), before);
        }
    }

    std::fs::write(&memory_index, "# Memory\n\n- 2026-01-01 existing fact\n").unwrap();
    std::fs::write(&topic, "# Topic\n\nSafe notes.\n").unwrap();
    for (target, old_text) in [
        (&memory_index, "- 2026-01-01 existing fact"),
        (&topic, "Safe notes."),
    ] {
        let before = std::fs::read_to_string(target).unwrap();
        for (label, secret) in [("openai key", openai_key), ("injected secret", injected)] {
            let new_text = format!("{old_text} {secret}");
            let err = edit
                .execute(
                    edit_args(target, old_text, &new_text),
                    ctx("builtin__edit_file"),
                )
                .await
                .expect_err(label);
            let message = failed_message(err);
            assert!(
                message.contains("refusing to write secret to memory"),
                "{label}: {message}"
            );
            assert!(
                !message.contains(secret),
                "secret echoed in error: {message}"
            );
            assert_eq!(std::fs::read_to_string(target).unwrap(), before);
        }
    }
}

#[tokio::test]
async fn anti_wipe_guard_blocks_bulk_overwrite_but_allows_targeted_edits() {
    let env = test_env();
    let tools = tools(&env.paths, Vec::new());
    let write = tool_by_name(&tools, "builtin__write_file");
    let edit = tool_by_name(&tools, "builtin__edit_file");
    let memory_index = env.paths.memory_index_path();
    let initial = "# Memory\n\n- 2026-01-01 fact one\n- 2026-01-02 fact two\n- 2026-01-03 fact three\n- 2026-01-04 fact four\n";
    std::fs::write(&memory_index, initial).unwrap();

    let wiped = "# Memory\n\n- 2026-01-01 fact one\n";
    let err = write
        .execute(write_args(&memory_index, wiped), ctx("builtin__write_file"))
        .await
        .expect_err("bulk overwrite must be refused");
    let message = failed_message(err);
    assert!(
        message.contains("refusing bulk overwrite of MEMORY.md"),
        "message: {message}"
    );
    assert!(
        message.contains("4 existing facts would drop to 1"),
        "message: {message}"
    );
    assert!(message.contains("builtin__edit_file"), "message: {message}");
    assert_eq!(std::fs::read_to_string(&memory_index).unwrap(), initial);

    let all_facts = "- 2026-01-01 fact one\n- 2026-01-02 fact two\n- 2026-01-03 fact three\n- 2026-01-04 fact four";
    let err = edit
        .execute(
            edit_args(&memory_index, all_facts, "- 2026-01-01 fact one"),
            ctx("builtin__edit_file"),
        )
        .await
        .expect_err("bulk edit must be refused");
    let message = failed_message(err);
    assert!(
        message.contains("refusing bulk overwrite of MEMORY.md"),
        "message: {message}"
    );
    assert_eq!(std::fs::read_to_string(&memory_index).unwrap(), initial);

    edit.execute(
        edit_args(
            &memory_index,
            "- 2026-01-04 fact four",
            "- 2026-01-04 fact four updated",
        ),
        ctx("builtin__edit_file"),
    )
    .await
    .expect("targeted edit must succeed");
    let after = std::fs::read_to_string(&memory_index).unwrap();
    assert!(after.contains("fact four updated"));
    assert!(after.contains("fact one"));
    assert!(after.contains("fact two"));
    assert!(after.contains("fact three"));
}

#[tokio::test]
async fn soul_and_skill_writes_require_approval_in_restricted_and_allow_in_full_access() {
    let env = test_env();
    let soul = env.paths.soul_path();
    let metis_skill = env.paths.skills_dir().join("demo").join("SKILL.md");
    let shared_skill = env.shared_skills_dir.join("shared-demo").join("SKILL.md");

    assert!(is_soul_path_real(&env.paths, &soul));
    assert!(!is_soul_path_real(
        &env.paths,
        &env.paths.memory_index_path()
    ));
    assert!(is_skill_path_real(
        &env.paths,
        &metis_skill,
        Some(&env.shared_skills_dir)
    ));
    assert!(is_skill_path_real(
        &env.paths,
        &shared_skill,
        Some(&env.shared_skills_dir)
    ));

    let restricted = restricted_policy(&env);
    let full = full_access_policy(&env);

    for (target, label) in [
        (&soul, "soul"),
        (&metis_skill, "metis skill"),
        (&shared_skill, "shared skill"),
    ] {
        for tool in ["write_file", "edit_file"] {
            let args = if tool == "write_file" {
                write_args(target, "content")
            } else {
                edit_args(target, "old", "new")
            };
            match decide(&restricted, tool, args.clone()) {
                ToolPolicyDecision::RequireApproval { summary } => {
                    assert!(
                        summary.contains(&target.to_string_lossy().to_string()),
                        "{label} {tool}: {summary}"
                    );
                    assert!(
                        summary.contains(&format!("builtin__{tool}")),
                        "{label} {tool}: {summary}"
                    );
                }
                other => panic!("expected RequireApproval for {label} {tool}, got {other:?}"),
            }
            assert_eq!(
                decide(&full, tool, args),
                ToolPolicyDecision::Allow,
                "{label} {tool} in FullAccess"
            );
        }
        assert_eq!(
            decide(
                &restricted,
                "read_file",
                json!({"path": target.to_string_lossy()})
            ),
            ToolPolicyDecision::Allow
        );
    }

    assert_eq!(
        decide(
            &restricted,
            "write_file",
            write_args(&env.paths.workspace_dir.join("notes.txt"), "x")
        ),
        ToolPolicyDecision::Allow
    );
}

#[tokio::test]
async fn protected_paths_remain_hard_denied_in_both_modes_for_all_tools() {
    let env = test_env();
    let restricted = restricted_policy(&env);
    let full = full_access_policy(&env);

    // Tier 1: runtime data paths remain hard-denied for both reads and writes.
    let hard_denied_all = [
        env.paths.database_path(),
        env.paths.memory_history_path(),
        env.paths.data_dir.join("runtime.txt"),
    ];
    for path in &hard_denied_all {
        let path_str = path.to_string_lossy().to_string();
        assert!(
            is_protected_path(&env.paths, path),
            "expected protected: {}",
            path.display()
        );
        for (policy, mode) in [(&restricted, "restricted"), (&full, "full")] {
            let cases = [
                ("read_file", json!({"path": &path_str})),
                ("write_file", json!({"path": &path_str, "content": "x"})),
                (
                    "edit_file",
                    json!({"path": &path_str, "old_text": "a", "new_text": "b"}),
                ),
                (
                    "shell",
                    json!({"command": format!("Get-Content \"{}\"", path.display())}),
                ),
            ];
            for (tool, args) in cases {
                let decision = decide(policy, tool, args);
                assert!(
                    matches!(decision, ToolPolicyDecision::Deny { .. }),
                    "{mode} {tool} {path_str}: {decision:?}"
                );
            }
        }
    }

    // Tier 2: config.toml and non-workspace home config files are read-only
    // (read_file and safe read-only shell allowed; writes/edits/mutating shell hard-denied).
    let readonly_config = [env.paths.config_path(), env.paths.home_dir.join("mcp.json")];
    for path in &readonly_config {
        let path_str = path.to_string_lossy().to_string();
        assert!(
            is_protected_path(&env.paths, path),
            "expected write-protected: {}",
            path.display()
        );
        for (policy, mode) in [(&restricted, "restricted"), (&full, "full")] {
            assert_eq!(
                decide(policy, "read_file", json!({"path": &path_str})),
                ToolPolicyDecision::Allow,
                "{mode} read_file {path_str}"
            );
            assert_eq!(
                decide(
                    policy,
                    "shell",
                    json!({"command": format!("Get-Content \"{}\"", path.display())})
                ),
                ToolPolicyDecision::Allow,
                "{mode} readonly shell {path_str}"
            );
            for (tool, args) in [
                ("write_file", json!({"path": &path_str, "content": "x"})),
                (
                    "edit_file",
                    json!({"path": &path_str, "old_text": "a", "new_text": "b"}),
                ),
                (
                    "shell",
                    json!({"command": format!("Set-Content \"{}\" 'hacked'", path.display())}),
                ),
                (
                    "shell",
                    json!({"command": format!("echo x >> \"{}\"", path.display())}),
                ),
            ] {
                let decision = decide(policy, tool, args);
                assert!(
                    matches!(decision, ToolPolicyDecision::Deny { .. }),
                    "{mode} {tool} {path_str}: {decision:?}"
                );
            }
        }
    }
}

#[test]
fn shell_protected_path_classifier_allows_skills_and_memory_but_denies_hard_redlines() {
    let env = test_env();
    let allowed = [
        "cat ~/.metis/skills/demo/SKILL.md".to_string(),
        "cat ~/.agents/skills/shared-demo/SKILL.md".to_string(),
        "cat ~/.metis/workspace/notes.txt".to_string(),
        "cat ~/.metis/memory/topic.md".to_string(),
        "cat ~/.metis/MEMORY.md".to_string(),
        "cat ~/.metis/SOUL.md".to_string(),
        "Get-Content D:\\other-project\\config.toml".to_string(),
        format!(
            "cat \"{}\"",
            env.paths.skills_dir().join("demo/SKILL.md").display()
        ),
        format!(
            "cat \"{}\"",
            env.shared_skills_dir.join("shared-demo/SKILL.md").display()
        ),
    ];
    for command in &allowed {
        assert!(
            !command_touches_protected_path(&env.paths, command),
            "expected allowed: {command}"
        );
    }

    let protected = [
        "Get-Content ~/.metis/metis.db".to_string(),
        "cat ~/.metis/memory-history.json".to_string(),
        "cat memory-history.json".to_string(),
        "cat ~/.metis/mcp.json".to_string(),
        "ls ~/.metis".to_string(),
        "cat ~/.metis/config.toml".to_string(),
        "Set-Content ..\\config.toml hi".to_string(),
        "cat $env:LOCALAPPDATA/metis/metis.db".to_string(),
        format!("Get-Content \"{}\"", env.paths.config_path().display()),
        format!("Get-Content \"{}\"", env.paths.database_path().display()),
        format!(
            "Get-Content \"{}\"",
            env.paths.memory_history_path().display()
        ),
        format!("Get-ChildItem \"{}\"", env.paths.data_dir.display()),
        format!(
            "Get-ChildItem \"{}\"",
            env.paths.home_dir.join("mcp.json").display()
        ),
    ];
    for command in &protected {
        assert!(
            command_touches_protected_path(&env.paths, command),
            "expected protected: {command}"
        );
    }

    let policy = restricted_policy(&env);
    for command in [
        "cat ~/.metis/skills/demo/SKILL.md",
        "cat ~/.agents/skills/shared-demo/SKILL.md",
        "cat ~/.metis/config.toml",
        "cat ~/.metis/mcp.json",
    ] {
        let decision = decide(&policy, "shell", json!({"command": command}));
        assert!(
            matches!(
                decision,
                ToolPolicyDecision::Allow | ToolPolicyDecision::RequireApproval { .. }
            ),
            "unexpected decision for {command}: {decision:?}"
        );
    }
    for command in [
        "Set-Content ~/.metis/config.toml 'hacked'",
        "echo x > ~/.metis/mcp.json",
        "cat memory-history.json",
        "cat $env:LOCALAPPDATA/metis/metis.db",
    ] {
        let decision = decide(&policy, "shell", json!({"command": command}));
        assert!(
            matches!(decision, ToolPolicyDecision::Deny { .. }),
            "expected deny for {command}: {decision:?}"
        );
    }
}
