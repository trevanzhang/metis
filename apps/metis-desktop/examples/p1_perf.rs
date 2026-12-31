//! Offline CPU and snapshot measurements. No GPUI layout, GPU or network.
use metis_core::AppPaths;
use metis_desktop::{
    backend::Backend,
    credentials::MemoryCredentialStore,
    markdown::{MarkdownCache, parse_markdown},
    state::{DisplayMessage, StreamRefresh},
};
use std::{hint::black_box, sync::Arc, time::Instant};

fn measure(label: &str, mut f: impl FnMut()) {
    f();
    let mut samples: Vec<_> = (0..41)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64() * 1000.
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    println!(
        "{label} n=41 median_ms={:.5} p95_ms={:.5}",
        samples[20], samples[38]
    );
}

fn markdown() {
    let sample = "## Sample\n\nHello **世界** and `abc`\n\n- item A\n- item B\n\n".repeat(16);
    for n in [1, 50, 200] {
        let mut rows: Vec<_> = (0..n)
            .map(|i| (i.to_string(), format!("{i}\n{sample}")))
            .collect();
        for changing in [false, true] {
            let mut cache = MarkdownCache::default();
            let mut original = rows.clone();
            measure(&format!("uncached n={n} changing={changing}"), || {
                if changing {
                    original.last_mut().unwrap().1.push('字');
                }
                for (_, content) in &original {
                    black_box(parse_markdown(black_box(content)));
                }
            });
            measure(&format!("cached n={n} changing={changing}"), || {
                if changing {
                    rows.last_mut().unwrap().1.push('字');
                }
                for (id, content) in &rows {
                    black_box(cache.blocks(id, black_box(content)));
                }
            });
            for (id, content) in &rows {
                assert_eq!(cache.blocks(id, content).as_ref(), parse_markdown(content));
            }
        }
    }
}

// Controlled render boundaries; counts requests, not frames painted by GPUI.
fn refresh_requests() {
    for per_frame in [1, 16, 512] {
        let mut gate = StreamRefresh::default();
        let mut rows = [DisplayMessage::assistant("a", "")];
        let mut notifications = 0;
        for i in 1..=512 {
            notifications += usize::from(gate.chat_delta(&mut rows, "a", "测试ab"));
            if i % per_frame == 0 {
                assert!(gate.begin_render());
            }
        }
        assert_eq!(notifications, 512 / per_frame);
        assert_eq!(rows[0].content, "测试ab".repeat(512));
        println!("512 deltas, {per_frame} per simulated frame: requests 512 -> {notifications}");
    }
}
#[tokio::main(worker_threads = 2)]
async fn main() {
    markdown();
    refresh_requests();
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let shared = dir.path().join("shared");
    for i in 0..40 {
        let root = shared.join(format!("skill-{i}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("SKILL.md"),
            format!(
                "---\nname: skill-{i}\ndescription: Test skill {i}\n---\n{}",
                "demo ".repeat(200)
            ),
        )
        .unwrap();
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let b = Backend::open_with_shared_skills_dir(
        paths,
        Some(shared),
        Arc::new(MemoryCredentialStore::new()),
        tx,
    )
    .unwrap();
    b.new_session().unwrap();
    assert_eq!(b.snapshot().memory_skills.skills.len(), 42);
    measure("snapshot 1 session 42 skills", || {
        black_box(b.snapshot());
    });
    measure("explicit refresh 42 skills", || {
        black_box(b.refresh_memory_skills());
        while rx.try_recv().is_ok() {}
    });
}
