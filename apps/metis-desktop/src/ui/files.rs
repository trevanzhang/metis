use super::*;
use composer_images::DraftImage;
use metis_core::{FileSource, MAX_FILES, MAX_TEXT_BYTES};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Mentions {
    pub(super) range: Option<Range<usize>>,
    matches: Vec<String>,
    selected: usize,
    sequence: u64,
    loading: bool,
}

fn query(input: &InputState) -> Option<Range<usize>> {
    if !input.selected_range.is_empty() || input.is_composing() {
        return None;
    }
    let end = input.cursor_offset();
    let prefix = input.content.get(..end)?;
    let start = prefix.rfind('@')?;
    let before = prefix[..start].chars().next_back();
    if before.is_some_and(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
        || prefix[start + 1..].contains(char::is_whitespace)
        || input
            .atomic_tokens
            .iter()
            .any(|token| token.range.contains(&start))
    {
        return None;
    }
    Some(start..end)
}

fn candidates(paths: AppPaths, needle: String) -> Vec<String> {
    let mut dirs = vec![paths.workspace_dir.clone()];
    let mut names = Vec::new();
    let mut budget = 50000usize;
    let needle = needle.replace('\\', "/").to_lowercase();
    'scan: while let Some(dir) = dirs.pop() {
        if paths.is_hard_protected_data_path(&dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                break 'scan;
            }
            budget -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !matches!(
                    entry.file_name().to_str(),
                    Some(".git" | "node_modules" | "target" | ".venv" | "dist" | "__pycache__")
                ) {
                    dirs.push(path);
                }
            } else if kind.is_file()
                && let Ok(relative) = path.strip_prefix(&paths.workspace_dir)
            {
                let name = relative.to_string_lossy().replace('\\', "/");
                let lower = name.to_lowercase();
                if lower.contains(&needle) {
                    let base = lower.rsplit('/').next().unwrap_or_default();
                    names.push((!base.starts_with(&needle), name.len(), name));
                }
            }
        }
    }
    names.sort_unstable();
    names
        .into_iter()
        .take(30)
        .map(|(_, _, name)| name)
        .collect()
}

enum Picked {
    Reference(String),
    Text(String, Vec<u8>),
    Image(String, DecodedImage),
}

fn read_selected(paths: &AppPaths, path: &Path) -> Result<Picked, String> {
    let real = paths.checked_input_file(path)?;
    if let Ok(relative) = real.strip_prefix(&paths.workspace_dir) {
        return Ok(Picked::Reference(
            relative.to_string_lossy().replace('\\', "/"),
        ));
    }
    if paths.is_within_workspace(&real) {
        return Err("请用 @ 引用此文件".into());
    }
    read_snapshot(&real)
}

fn read_snapshot(real: &Path) -> Result<Picked, String> {
    use std::io::Read;
    let name = real
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    if let Some(decoded) = composer_images::read_image_file(real)? {
        return Ok(Picked::Image(name, decoded));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(real)
        .and_then(|f| f.take(MAX_TEXT_BYTES as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| "读取失败".to_string())?;
    if bytes.len() > MAX_TEXT_BYTES {
        return Err("文本上限 128 KiB".into());
    }
    if bytes.starts_with(b"%PDF-") || bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        return Err("仅支持 UTF-8 文本和图片".into());
    }
    Ok(Picked::Text(name, bytes))
}

impl MetisView {
    pub(super) fn preview_reference(
        &mut self,
        message_id: &str,
        block: usize,
        byte: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(message) = self.messages.iter().find(|m| m.id == message_id) else {
            return;
        };
        if !message
            .attachments
            .iter()
            .any(|a| matches!(a.source, Some(FileSource::Workspace { .. })))
        {
            return;
        }
        let blocks =
            plain_blocks_from_ast(&self.markdown_cache.blocks(&message.id, &message.content));
        let mut cursor = 0;
        for (index, line) in blocks.iter().enumerate().take(block + 1) {
            let Some(offset) = message.content[cursor..].find(line) else {
                return;
            };
            cursor += offset;
            if index == block {
                cursor += byte;
                break;
            }
            cursor += line.len();
        }
        let Some(file) = message.attachments.iter().find(|a| {
            a.reference
                .is_some_and(|span| (span.start..span.end).contains(&cursor))
        }) else {
            return;
        };
        let Some(FileSource::Workspace { root, relative }) = &file.source else {
            return;
        };
        let paths = self.input_paths();
        if root != &paths.workspace_dir || !self.snapshot.workspace.available {
            self.set_notice(NoticeLevel::Warning, "原工作区已不可用", None);
            return;
        }
        let path = root.join(relative);
        let id = file.id.clone();
        let epoch = self.session_epoch;
        let task = cx.background_executor().spawn(async move {
            let real = paths.checked_input_file(&path)?;
            if !paths.is_within_workspace(&real) {
                return Err("文件已移出工作区".to_string());
            }
            read_snapshot(&real)
        });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |view, cx| {
                if view.session_epoch != epoch {
                    return;
                }
                match result {
                    Ok(Picked::Text(_, bytes)) => {
                        view.reference_preview = Some(DraftImage {
                            source: None,
                            id: id.clone(),
                            number: 0,
                            mime_type: "text/plain".into(),
                            bytes,
                            width: 0,
                            height: 0,
                            preview: None,
                            tokenized: false,
                        })
                    }
                    Ok(Picked::Image(_, decoded)) => {
                        let mut preview = ComposerState::new();
                        preview.insert_decoded(id.clone(), decoded);
                        view.reference_preview = preview.items.pop();
                    }
                    Ok(Picked::Reference(_)) => return,
                    Err(error) => {
                        view.set_notice(NoticeLevel::Warning, error, None);
                        cx.notify();
                        return;
                    }
                }
                view.history_preview = Some(id);
                cx.notify();
            });
        })
        .detach();
    }

    fn input_paths(&self) -> AppPaths {
        self.file_paths
            .with_workspace_root(Some(&self.snapshot.workspace.root))
    }

    pub(super) fn close_mentions(&mut self) {
        self.mentions.range = None;
        self.mentions.sequence = self.mentions.sequence.wrapping_add(1);
        self.mentions.matches.clear();
    }

    pub(super) fn update_mentions(&mut self, typed_at: bool, cx: &mut Context<Self>) {
        let previous = self.mentions.range.take();
        self.close_mentions();
        if self.editing_queue_id.is_some() || !self.snapshot.workspace.available {
            return;
        }
        let Some(range) = query(&self.input) else {
            return;
        };
        if !typed_at && previous.is_none_or(|old| old.start != range.start) {
            return;
        }
        let needle = self.input.content[range.start + 1..range.end].to_owned();
        self.mentions.range = Some(range);
        self.mentions.selected = 0;
        self.mentions.loading = true;
        let sequence = self.mentions.sequence;
        let paths = self.input_paths();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |weak, cx| {
            executor.timer(std::time::Duration::from_millis(85)).await;
            if !weak
                .read_with(cx, |view, _| view.mentions.sequence == sequence)
                .unwrap_or(false)
            {
                return;
            }
            let results = executor
                .spawn(async move { candidates(paths, needle) })
                .await;
            let _ = weak.update(cx, |view, cx| {
                if view.mentions.sequence == sequence {
                    view.mentions.matches = results;
                    view.mentions.loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn add_reference(&mut self, relative: String, offset: usize) {
        let id = uuid::Uuid::new_v4().to_string();
        self.input
            .insert_token_at(offset, id.clone(), format!("@{relative}"));
        self.composer_images.items.push(DraftImage {
            source: Some(FileSource::Workspace {
                root: self.snapshot.workspace.root.clone(),
                relative,
            }),
            id,
            number: 0,
            mime_type: "application/x-metis-reference".into(),
            width: 0,
            height: 0,
            bytes: vec![],
            preview: None,
            tokenized: true,
        });
    }

    fn confirm_reference(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(relative) = self.mentions.matches.get(index).cloned() else {
            return;
        };
        let Some(range) = self.mentions.range.clone() else {
            return;
        };
        self.close_mentions();
        if query(&self.input) != Some(range.clone()) {
            return;
        }
        if self.composer_images.items.len() >= MAX_FILES {
            self.set_notice(NoticeLevel::Warning, "最多添加 12 个文件或引用", None);
            cx.notify();
            return;
        }
        self.input.replace_range(range.clone(), "");
        self.add_reference(relative, range.start);
        self.after_field_changed(FieldId::Composer, window, cx);
    }

    pub(super) fn mention_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.mentions.range.is_none() {
            return false;
        }
        let count = self.mentions.matches.len();
        match key {
            "escape" => self.close_mentions(),
            "down" | "up" if count > 0 => {
                self.mentions.selected =
                    (self.mentions.selected + if key == "up" { count - 1 } else { 1 }) % count;
            }
            "enter" | "tab" => self.confirm_reference(self.mentions.selected, window, cx),
            "up" | "down" => {}
            _ => return false,
        }
        cx.stop_propagation();
        cx.notify();
        true
    }

    pub(super) fn render_mentions(&self, height: f32, cx: &mut Context<Self>) -> AnyElement {
        let mut panel = div()
            .absolute()
            .left(px(COMPOSER_OUTER_PADDING))
            .right(px(COMPOSER_OUTER_PADDING))
            .bottom(px(composer_popup_bottom(height)))
            .p(px(6.))
            .rounded(px(10.))
            .occlude()
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .shadow(shadow_popup())
            .text_size(px(13.))
            .text_color(text_primary());
        if self.mentions.matches.is_empty() {
            panel = panel.child(if self.mentions.loading {
                "正在查找文件…"
            } else {
                "未找到工作区文件"
            });
        }
        let first = self.mentions.selected / 6 * 6;
        for (index, name) in self.mentions.matches.iter().enumerate().skip(first).take(6) {
            let (dir, file) = name.rsplit_once('/').unwrap_or(("", name));
            panel = panel.child(
                div()
                    .id(("reference", index))
                    .flex()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(index == self.mentions.selected, |row| {
                        row.bg(surface_hover())
                    })
                    .hover(|row| row.bg(surface_hover()))
                    .tooltip(tooltip_string(name.clone()))
                    .child(div().truncate().child(file.to_string()))
                    .child(
                        div()
                            .truncate()
                            .text_color(text_muted())
                            .child(dir.to_string()),
                    )
                    .on_click(cx.listener(move |view, _event: &ClickEvent, window, cx| {
                        view.confirm_reference(index, window, cx);
                    })),
            );
        }
        panel.into_any_element()
    }

    pub(super) fn choose_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toolbar_focus.clear();
        self.close_mentions();
        if self.editing_queue_id.is_some() || self.composer_images.importing {
            self.set_notice(NoticeLevel::Info, "请先完成队列编辑或文件读取", None);
            return;
        }
        let owner = self.hwnd;
        let picker = cx.background_executor().spawn(async move {
            crate::platform::windows::folder_picker::pick_paths(owner, false)
        });
        let generation = self.composer_images.generation;
        cx.spawn_in(window, async move |weak, cx| {
            let selection = picker.await;
            let _ = weak.update_in(cx, |view, window, cx| {
                if generation != view.composer_images.generation {
                    return;
                }
                match selection {
                    Ok(Some(paths)) => view.import_files(paths, window, cx),
                    Ok(None) => {}
                    Err(error) => view.set_notice(NoticeLevel::Error, error, None),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn import_files(
        &mut self,
        files: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_queue_id.is_some()
            || !self.snapshot.workspace.available
            || self.workspace_change_pending()
        {
            self.set_notice(
                NoticeLevel::Warning,
                "请先结束队列编辑并确认工作区可用",
                None,
            );
            cx.notify();
            return;
        }
        if self.composer_images.items.len() + self.composer_images.errors.len() + files.len()
            > MAX_FILES
            || self.composer_images.importing
        {
            self.set_notice(
                NoticeLevel::Warning,
                "请等待读取完成，每条消息最多添加 12 个文件或引用",
                None,
            );
            cx.notify();
            return;
        }
        self.close_mentions();
        self.active_field = FieldId::Composer;
        let paths = self.input_paths();
        let root = paths.workspace_dir.clone();
        let generation = self.composer_images.generation;
        self.composer_images.importing = true;
        self.input
            .add_anchor("pick".to_owned(), self.input.selected_range.start);
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            for file in files {
                let name = file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let paths = paths.clone();
                let result = executor
                    .spawn(async move { read_selected(&paths, &file) })
                    .await;
                let _ = weak.update_in(cx, |view, window, cx| {
                    if generation != view.composer_images.generation
                        || root != view.snapshot.workspace.root
                    {
                        return;
                    }
                    if let Err(error) = result.and_then(|picked| view.apply_file(picked)) {
                        view.composer_images
                            .errors
                            .push(format!("{name} · {error}"));
                    }
                    view.after_field_changed(FieldId::Composer, window, cx);
                });
            }
            let _ = weak.update_in(cx, |view, _, cx| {
                if generation == view.composer_images.generation {
                    view.input.remove_anchor("pick");
                    view.composer_images.importing = false;
                    if let Some(error) = view.composer_images.errors.first() {
                        view.set_notice(NoticeLevel::Warning, error.clone(), None);
                    }
                    if root != view.snapshot.workspace.root {
                        view.set_notice(NoticeLevel::Warning, "工作区已更换，请重新选择文件", None);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn apply_file(&mut self, picked: Picked) -> Result<(), String> {
        if self.composer_images.items.len() >= MAX_FILES {
            return Err("文件数量已达上限".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        match picked {
            Picked::Reference(relative) => {
                let offset = self.input.anchor_offset("pick").ok_or("插入位置已删除")?;
                self.add_reference(relative, offset);
            }
            Picked::Image(name, decoded) => {
                self.composer_images
                    .insert_decoded(id, decoded)
                    .ok_or("图片数量已达上限")?;
                if let Some(item) = self.composer_images.items.last_mut() {
                    item.source = Some(FileSource::External(name));
                    item.tokenized = false;
                }
            }
            Picked::Text(name, bytes) => {
                let total = self
                    .composer_images
                    .items
                    .iter()
                    .filter(|i| i.mime_type == "text/plain")
                    .map(|i| i.bytes.len())
                    .sum::<usize>();
                if total + bytes.len() > MAX_TEXT_BYTES {
                    return Err("文本合计超过 128 KiB".into());
                }
                self.composer_images.items.push(DraftImage {
                    source: Some(FileSource::External(name)),
                    id,
                    number: 0,
                    mime_type: "text/plain".into(),
                    bytes,
                    width: 0,
                    height: 0,
                    preview: None,
                    tokenized: false,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_follow_cjk_but_skip_email_and_existing_tokens() {
        let mut input = InputState::new();
        input.set_content("a@host");
        assert!(query(&input).is_none());
        input.set_content("核对@src/a");
        assert_eq!(query(&input), Some(6..12));
        input.set_content("");
        input.insert_token("test", "@src/a");
        assert!(query(&input).is_none());
    }

    #[test]
    fn selected_files_are_classified_before_reading() {
        let temp = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_home(temp.path().join("home"));
        paths.ensure_directories().unwrap();
        let inside = paths.workspace_dir.join("same.txt");
        let outside = temp.path().join("same.txt");
        std::fs::write(&inside, "workspace").unwrap();
        std::fs::write(&outside, "snapshot").unwrap();
        assert!(
            matches!(read_selected(&paths,&inside),Ok(Picked::Reference(name)) if name=="same.txt")
        );
        let snapshot = read_selected(&paths, &outside).unwrap();
        std::fs::write(&outside, "changed").unwrap();
        assert!(
            matches!(snapshot,Picked::Text(name,data) if name=="same.txt" && data==b"snapshot")
        );
        std::fs::write(paths.database_path(), "private").unwrap();
        assert!(read_selected(&paths, &paths.database_path()).is_err());
        std::fs::write(&outside, [0, 1]).unwrap();
        assert!(read_selected(&paths, &outside).is_err());
    }
}
