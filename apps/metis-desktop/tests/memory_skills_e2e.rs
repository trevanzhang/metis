//! End-to-end coverage for file-first memory and skills wiring:
//! multi-root discovery, progressive prompt injection, host memory
//! operations, per-turn prompt freshness and `/skill` invocation expansion.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_core::{AccessMode, AppPaths, MessageRole, RunStatus};
use metis_desktop::backend::{
    Backend, BackendEvent, ModelSettingsInput, StateSnapshot, build_memory_skills_snapshot,
};
use metis_desktop::credentials::{CredentialStore, MemoryCredentialStore};
use metis_desktop::state::SkillSourceKind;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-secret-123";
const SKILL_BODY_SENTINEL: &str = "SKILL_BODY_ONLY_SENTINEL_9f2c";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    shared_dir: PathBuf,
    backend: Backend,
    rx: UnboundedReceiver<BackendEvent>,
}

fn open_context() -> Context {
    let dir = tempfile::tempdir().expect("create temp dir");
    let home = dir.path().join("home");
    let shared_dir = dir.path().join("shared-skills");
    std::fs::create_dir_all(&home).expect("create home");
    std::fs::create_dir_all(&shared_dir).expect("create shared skills dir");
    let paths = AppPaths::from_home(&home);
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, rx) = unbounded_channel();
    let backend = Backend::open_with_shared_skills_dir(
        paths.clone(),
        Some(shared_dir.clone()),
        creds as Arc<dyn CredentialStore>,
        tx,
    )
    .expect("open backend");
    Context {
        _dir: dir,
        paths,
        shared_dir,
        backend,
        rx,
    }
}

fn configure_model(backend: &Backend, base_url: &str) {
    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: base_url.to_string(),
            model_name: "mock-model".to_string(),
            api_key: MODEL_KEY.to_string(),
            clear_api_key: false,
        })
        .expect("save model settings");
}

fn write_skill(
    root: &Path,
    dir_name: &str,
    name: &str,
    description: &str,
    hidden: bool,
    body: &str,
) -> PathBuf {
    let skill_dir = root.join(dir_name);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    let skill_file = skill_dir.join("SKILL.md");
    let hidden_line = if hidden { "hidden: true\n" } else { "" };
    std::fs::write(
        &skill_file,
        format!("---\nname: {name}\ndescription: {description}\n{hidden_line}---\n{body}\n"),
    )
    .expect("write SKILL.md");
    skill_file
}

async fn wait_run_succeeded(backend: &Backend, needle: &str) -> StateSnapshot {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snap = backend.snapshot();
        let matched = snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Succeeded)
                && cur.messages.iter().any(|message| {
                    message.role == MessageRole::Assistant && message.content.contains(needle)
                })
        });
        if matched {
            return snap;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for run success; last snapshot: {snap:?}");
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn collect_strings(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                collect_strings(value, out);
            }
        }
        _ => {}
    }
}

/// Decoded text of every message sent to the mock model. Unlike
/// `request_contains_text` this avoids JSON escaping of Windows backslashes.
fn request_text(mock: &MockModelServer, index: usize) -> String {
    let body = mock.request_body(index);
    let mut out = String::new();
    if let Some(messages) = body.get("messages") {
        collect_strings(messages, &mut out);
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_discovers_multi_root_skills_with_override_and_hidden_filter() {
    let Context {
        _dir,
        paths,
        shared_dir,
        backend,
        rx: _rx,
    } = open_context();

    let metis_alpha = write_skill(
        &paths.skills_dir(),
        "alpha",
        "alpha",
        "来自 Metis 目录的 alpha",
        false,
        "metis alpha body",
    );
    write_skill(
        &shared_dir,
        "alpha",
        "alpha",
        "来自共享目录的 alpha（应被覆盖）",
        false,
        "shared alpha body",
    );
    let shared_beta = write_skill(
        &shared_dir,
        "beta",
        "beta",
        "共享目录的 beta 技能",
        false,
        "shared beta body",
    );
    write_skill(
        &shared_dir,
        "gamma-hidden",
        "gamma-hidden",
        "隐藏技能不应出现",
        true,
        "hidden body",
    );
    write_skill(
        &shared_dir,
        ".dot-skill",
        "dot-skill",
        "点目录不应被发现",
        false,
        "dot body",
    );

    let snap = backend.snapshot();
    let view = &snap.memory_skills;

    assert_eq!(
        view.metis_skills_dir,
        paths.skills_dir().display().to_string()
    );
    assert_eq!(
        view.shared_skills_dir.as_deref(),
        Some(shared_dir.display().to_string().as_str())
    );
    let names: Vec<&str> = view
        .skills
        .iter()
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["alpha", "beta", "create-skill", "find-skills"],
        "skills: {:?}",
        view.skills
    );

    let alpha = &view.skills[0];
    assert_eq!(alpha.source, SkillSourceKind::MetisHome);
    assert_eq!(alpha.skill_file, metis_alpha.display().to_string());
    assert!(alpha.description.contains("Metis"));
    assert!(!alpha.description.contains("共享"));

    let beta = &view.skills[1];
    assert_eq!(beta.source, SkillSourceKind::SharedAgents);
    assert_eq!(beta.skill_file, shared_beta.display().to_string());

    let create_skill = &view.skills[2];
    assert_eq!(create_skill.source, SkillSourceKind::MetisHome);
    let find_skills = &view.skills[3];
    assert_eq!(find_skills.source, SkillSourceKind::MetisHome);

    assert!(!view.skills.iter().any(|skill| skill.name == "gamma-hidden"));
    assert!(!view.skills.iter().any(|skill| skill.name == "dot-skill"));

    let disk = build_memory_skills_snapshot(&paths, Some(shared_dir.as_path()));
    assert_eq!(disk.skills, view.skills);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_prompt_injects_soul_memory_topics_and_skill_index_only() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("已收到记忆与技能")]).await;
    let Context {
        _dir,
        paths,
        shared_dir,
        backend,
        rx: _rx,
    } = open_context();

    std::fs::write(
        paths.soul_path(),
        "# Soul\n\n## How I work\n\n- SOUL_STYLE_SENTINEL 保持直接\n",
    )
    .expect("write SOUL.md");
    std::fs::write(
        paths.memory_dir().join("rust-notes.md"),
        "# Rust notes\n\nTOPIC_BODY_SENTINEL\n",
    )
    .expect("write topic file");
    let skill_file = write_skill(
        &shared_dir,
        "demo-skill",
        "demo-skill",
        "用于端到端测试的技能",
        false,
        SKILL_BODY_SENTINEL,
    );
    backend
        .add_memory_fact("FACT_SENTINEL 回复保持简体中文")
        .expect("add memory fact");
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("请总结当前配置".to_string())
        .expect("submit message");
    wait_run_succeeded(&backend, "已收到记忆与技能").await;

    assert_eq!(mock.request_count(), 1);
    let text = request_text(&mock, 0);

    assert!(text.contains("<soul>"), "missing soul section: {text}");
    assert!(text.contains("SOUL_STYLE_SENTINEL"), "missing soul body");
    assert!(text.contains("</soul>"));

    assert!(text.contains("<memory>"), "missing memory section");
    assert!(text.contains("FACT_SENTINEL"), "missing memory fact");
    assert!(text.contains("memory/rust-notes.md"), "missing topic index");
    assert!(text.contains("builtin__edit_file"));

    assert!(
        text.contains("<available_skills>"),
        "missing skills section"
    );
    let skill_path = skill_file.display().to_string();
    assert!(
        text.contains(&skill_path),
        "missing exact SKILL.md path {skill_path}: {text}"
    );
    assert!(text.contains("demo-skill (shared)"));
    assert!(text.contains("用于端到端测试的技能"));

    assert!(
        !text.contains(SKILL_BODY_SENTINEL),
        "full skill body must not be injected into the prompt"
    );
    assert!(
        !text.contains("TOPIC_BODY_SENTINEL"),
        "topic file contents must stay on disk"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_memory_operations_update_files_history_and_snapshot() {
    let Context {
        _dir,
        paths,
        shared_dir: _shared_dir,
        backend,
        rx: _rx,
    } = open_context();

    backend
        .add_memory_fact("回复保持简体中文")
        .expect("add first fact");
    let added = backend
        .add_memory_fact("技术术语保留英文")
        .expect("add second fact");
    assert!(added.contains("MEMORY.md"), "message: {added}");

    let memory_md = std::fs::read_to_string(paths.memory_index_path()).expect("read MEMORY.md");
    assert!(memory_md.contains("回复保持简体中文"));
    assert!(memory_md.contains("技术术语保留英文"));
    let history_file = paths.memory_history_path();
    let history_raw = std::fs::read_to_string(&history_file).expect("read memory-history.json");
    assert!(history_raw.contains("回复保持简体中文"));

    let snap = backend.snapshot();
    let view = &snap.memory_skills;
    assert_eq!(view.memory_facts.len(), 2);
    assert_eq!(
        view.memory_path,
        paths.memory_index_path().display().to_string()
    );
    assert_eq!(view.memory_dir, paths.memory_dir().display().to_string());
    assert_eq!(view.soul_path, paths.soul_path().display().to_string());
    assert_eq!(view.history.len(), 2);
    assert_eq!(view.history[0].actor_label, "用户");
    assert!(view.history[0].undoable);
    assert!(view.history[0].time_label.len() >= 16);

    let forgotten = backend
        .forget_memory_fact("技术术语保留英文")
        .expect("forget second fact");
    assert!(forgotten.contains("移除"), "message: {forgotten}");
    let memory_md = std::fs::read_to_string(paths.memory_index_path()).expect("read MEMORY.md");
    assert!(memory_md.contains("回复保持简体中文"));
    assert!(!memory_md.contains("技术术语保留英文"));
    let snap = backend.snapshot();
    let view = &snap.memory_skills;
    assert_eq!(view.memory_facts.len(), 1);
    assert_eq!(view.history[0].actor_label, "用户");
    assert_eq!(view.history[0].added.len(), 0);
    assert_eq!(view.history[0].removed.len(), 1);

    let undone = backend.undo_memory_change().expect("undo memory change");
    assert!(undone.contains("撤销"), "message: {undone}");
    let memory_md = std::fs::read_to_string(paths.memory_index_path()).expect("read MEMORY.md");
    assert!(memory_md.contains("回复保持简体中文"));
    assert!(memory_md.contains("技术术语保留英文"));
    let snap = backend.snapshot();
    let view = &snap.memory_skills;
    assert_eq!(view.memory_facts.len(), 2);
    assert_eq!(view.history[0].actor_label, "撤销");
    assert!(!view.history[0].undoable);
    assert!(view.history.iter().any(|entry| entry.undoable));
    let history_raw = std::fs::read_to_string(&history_file).expect("read memory-history.json");
    assert!(history_raw.contains("\"undo\""));

    let before_history = view.history.clone();
    let secret = backend.add_memory_fact("我的密钥 sk-abcdefghijklmnopqrstuvwx 请保存");
    let error = secret.expect_err("secret-looking fact must be rejected");
    assert!(error.contains("敏感"), "error: {error}");
    let memory_md = std::fs::read_to_string(paths.memory_index_path()).expect("read MEMORY.md");
    assert!(!memory_md.contains("sk-abcdefghijklmnopqrstuvwx"));
    let snap = backend.snapshot();
    assert_eq!(snap.memory_skills.memory_facts.len(), 2);
    assert_eq!(snap.memory_skills.history, before_history);

    let empty = backend.add_memory_fact("   ");
    assert!(empty.is_err(), "blank fact must be rejected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_refreshes_between_turns_after_memory_and_skill_changes() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("第一轮回答-ONE"),
        MockModelResponse::text("第二轮回答-TWO"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        shared_dir,
        backend,
        rx: _rx,
    } = open_context();

    let transient_file = write_skill(
        &shared_dir,
        "transient-skill",
        "transient-skill",
        "第一轮存在，第二轮删除",
        false,
        SKILL_BODY_SENTINEL,
    );
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("第一轮问题".to_string())
        .expect("submit first turn");
    wait_run_succeeded(&backend, "第一轮回答-ONE").await;

    assert_eq!(mock.request_count(), 1);
    let first_prompt = request_text(&mock, 0);
    assert!(
        first_prompt.contains(&transient_file.display().to_string()),
        "first turn should list the initial skill"
    );
    assert!(!first_prompt.contains("LATER_FACT_SENTINEL"));
    assert!(!first_prompt.contains("SOUL_LATER_SENTINEL"));
    assert!(!first_prompt.contains("later-skill"));

    // Between turns: drop a skill, add a skill, add a memory fact and write SOUL.md.
    std::fs::remove_dir_all(transient_file.parent().expect("skill dir")).expect("remove skill");
    let later_file = write_skill(
        &paths.skills_dir(),
        "later-skill",
        "later-skill",
        "第二轮才出现的技能",
        false,
        SKILL_BODY_SENTINEL,
    );
    backend
        .add_memory_fact("LATER_FACT_SENTINEL 第二轮记忆")
        .expect("add fact between turns");
    std::fs::write(paths.soul_path(), "# Soul\n\nSOUL_LATER_SENTINEL\n")
        .expect("write SOUL between turns");

    backend
        .submit_message("第二轮问题".to_string())
        .expect("submit second turn");
    wait_run_succeeded(&backend, "第二轮回答-TWO").await;

    assert_eq!(mock.request_count(), 2);
    let second_prompt = request_text(&mock, 1);
    assert!(
        second_prompt.contains("LATER_FACT_SENTINEL"),
        "second turn must see the new memory fact"
    );
    assert!(
        second_prompt.contains("SOUL_LATER_SENTINEL"),
        "second turn must see the new SOUL.md"
    );
    assert!(
        second_prompt.contains(&later_file.display().to_string()),
        "second turn must see the newly added skill"
    );
    assert!(
        !second_prompt.contains("transient-skill"),
        "second turn must not see the removed skill"
    );
    assert!(!second_prompt.contains(SKILL_BODY_SENTINEL));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_skill_invocation_expands_prompt_but_persists_raw_user_text() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("技能执行完成")]).await;
    let Context {
        _dir,
        paths: _paths,
        shared_dir,
        backend,
        rx: _rx,
    } = open_context();

    let skill_file = write_skill(
        &shared_dir,
        "demo-skill",
        "demo-skill",
        "按步骤完成演示任务",
        false,
        SKILL_BODY_SENTINEL,
    );
    configure_model(&backend, &mock.base_url());

    let raw = "/demo-skill 请按技能输出结果";
    backend
        .submit_message(raw.to_string())
        .expect("submit skill invocation");
    let snap = wait_run_succeeded(&backend, "技能执行完成").await;

    assert_eq!(mock.request_count(), 1);
    let text = request_text(&mock, 0);
    let skill_path = skill_file.display().to_string();
    assert!(
        text.contains(&format!(
            "请先使用 builtin__read_file 读取技能文件 `{skill_path}`（技能：demo-skill），严格按其中的说明完成以下请求："
        )),
        "model prompt must direct read_file to the resolved SKILL.md: {text}"
    );
    assert!(text.contains("请按技能输出结果"));
    assert!(
        !text.contains(SKILL_BODY_SENTINEL),
        "the skill body itself must not be inlined"
    );

    let current = snap.current.as_ref().expect("current session");
    let user_messages: Vec<&str> = current
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(user_messages, vec![raw], "history must keep raw user text");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_prompt_states_sovereign_identity_and_live_access_mode() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("第一轮回答-RESTRICTED"),
        MockModelResponse::text("第二轮回答-FULL"),
    ])
    .await;
    let Context {
        _dir,
        paths: _paths,
        shared_dir,
        backend,
        rx: _rx,
    } = open_context();

    let public_file = write_skill(
        &shared_dir,
        "public-e2e",
        "public-e2e",
        "公共技能端到端测试",
        false,
        SKILL_BODY_SENTINEL,
    );
    configure_model(&backend, &mock.base_url());

    // Default mode is Restricted: the prompt must identify Metis as an
    // independent agent and report the live access mode.
    backend
        .submit_message("第一轮问题".to_string())
        .expect("submit first turn");
    wait_run_succeeded(&backend, "第一轮回答-RESTRICTED").await;

    assert_eq!(mock.request_count(), 1);
    let first_prompt = request_text(&mock, 0);
    assert!(
        first_prompt.contains("你是 Metis（墨提斯），独立运行在本机的原生桌面端 Agent"),
        "missing sovereign identity line: {first_prompt}"
    );
    assert!(
        first_prompt.contains(&format!("当前运行：Metis v{}", env!("CARGO_PKG_VERSION"))),
        "missing runtime version line: {first_prompt}"
    );
    assert!(
        first_prompt.contains("当前模型：mock-model"),
        "missing active model name line: {first_prompt}"
    );
    assert!(
        first_prompt.contains("仍可通过 builtin__shell"),
        "prompt should tell model it can still access network via builtin__shell when MCP is off: {first_prompt}"
    );
    assert!(
        first_prompt.contains("你不是 Orca、Claude Code、Codex 或其他任何工具的子会话或附庸"),
        "missing independence clause: {first_prompt}"
    );
    assert!(
        first_prompt.contains("当前访问模式：限制访问（Restricted）"),
        "missing Restricted access mode line: {first_prompt}"
    );
    assert!(
        first_prompt.contains("公共技能目录 ~/.agents/skills 中的技能仅作为按需借用的外部能力参考"),
        "missing public skill boundary line: {first_prompt}"
    );
    assert!(
        first_prompt.contains("public-e2e (shared)"),
        "public skill index must still be injected: {first_prompt}"
    );
    assert!(
        first_prompt.contains(&public_file.display().to_string()),
        "public skill path must still be injected: {first_prompt}"
    );
    assert!(
        !first_prompt.contains("完全访问（FullAccess）"),
        "Restricted turn must not report FullAccess: {first_prompt}"
    );

    // Switching access mode must be reflected on the very next turn, and the
    // public skill stays invocable through the explicit `/<skill> <request>` form.
    backend
        .set_access_mode(AccessMode::FullAccess)
        .expect("switch to full access");
    backend
        .submit_message("/public-e2e 请按公共技能完成请求".to_string())
        .expect("submit second turn");
    wait_run_succeeded(&backend, "第二轮回答-FULL").await;

    assert_eq!(mock.request_count(), 2);
    let second_prompt = request_text(&mock, 1);
    assert!(
        second_prompt.contains("当前访问模式：完全访问（FullAccess）"),
        "missing FullAccess access mode line: {second_prompt}"
    );
    assert!(
        second_prompt.contains("%LOCALAPPDATA%\\metis\\"),
        "FullAccess prompt must mention the protected LOCALAPPDATA path: {second_prompt}"
    );
    assert!(
        !second_prompt.contains("限制访问（Restricted）"),
        "FullAccess turn must not report Restricted: {second_prompt}"
    );
    let skill_path = public_file.display().to_string();
    assert!(
        second_prompt.contains(&format!(
            "请先使用 builtin__read_file 读取技能文件 `{skill_path}`（技能：public-e2e），严格按其中的说明完成以下请求："
        )),
        "public skill must stay invocable via /<public-skill>: {second_prompt}"
    );
    assert!(second_prompt.contains("请按公共技能完成请求"));
    assert!(
        !second_prompt.contains(SKILL_BODY_SENTINEL),
        "the public skill body itself must not be inlined"
    );
}
