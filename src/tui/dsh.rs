//! DSH-only presentation and explicit clipboard handoff. No terminal escape writes.
use super::*;
use crate::fs_util::sanitize_single_line;
use crate::providers::dsh::{CHANGED, LOCATE, READ_ONLY};

impl TuiApp {
    pub(super) fn open_detail(&mut self, session: &Session) {
        let preview = self
            .provider_for(session.source)
            .map(|p| p.session_preview(session, DETAIL_PREVIEW_MESSAGES))
            .unwrap_or_default();
        self.detail_scroll = 0;
        self.overlay = Some(Overlay::SessionDetail {
            session: session.clone(),
            preview,
        });
    }

    pub(super) fn dsh_key(&mut self, session: &Session, code: KeyCode) {
        match code {
            KeyCode::Char('c') => self.pending_copy = Some(session.clone()),
            KeyCode::Char('r') => {
                if self.overlay.is_none() {
                    self.open_detail(session);
                }
                self.status_message = Some(LOCATE.into());
            }
            KeyCode::Char('a' | 'd') => self.status_message = Some(READ_ONLY.into()),
            KeyCode::Up | KeyCode::Char('k') => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.detail_scroll = self.detail_scroll.saturating_add(1)
            }
            KeyCode::Esc
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Char('q' | 'h' | 'H' | '?') => {
                self.overlay = None;
                self.status_message = None;
            }
            _ => {}
        }
    }

    pub(super) fn finish_copy(&mut self, s: &Session, copy: impl FnOnce(&str) -> bool) {
        let Some(id) = self
            .provider_for(ProviderKind::Dsh)
            .and_then(|p| p.copyable_id(s))
        else {
            self.overlay = None;
            self.status_message = Some(CHANGED.into());
            return;
        };
        let message = if copy(&id) {
            "已复制会话 ID，请粘贴到 DSH 侧栏搜索"
        } else {
            if self.overlay.is_none() {
                self.open_detail(s);
            }
            self.detail_scroll = 0;
            "无法复制，请手动选取完整 ID 到 DSH 搜索"
        };
        self.status_message = Some(message.into());
    }

    pub(super) fn dsh_query(&self) -> bool {
        self.session_query
            .split_whitespace()
            .any(|t| matches!(t.to_ascii_lowercase().as_str(), "src:dsh" | "source:dsh"))
    }

    pub(super) fn empty_sessions_hint(&self) -> String {
        let loaded = self.provider_for(ProviderKind::Dsh).is_some();
        if !loaded && self.dsh_query() {
            return "本次未加载 DSH，请用 --source dsh 启动".into();
        }
        if !self.session_query.is_empty() || self.quick_filter != QuickFilter::All {
            return "没有匹配项，Esc 清空搜索或筛选".into();
        }
        if loaded && (self.providers.len() == 1 || self.source_filter == Some(ProviderKind::Dsh)) {
            if let Some(note) = &self.dsh_note {
                return note.clone();
            }
            if self.directory_filter.is_none() {
                return "还没有保存到磁盘的 DSH 会话".into();
            }
        }
        "没有匹配的会话".into()
    }
}

pub(super) fn detail(
    frame: &mut Frame<'_>,
    area: Rect,
    s: &Session,
    preview: &[PreviewMessage],
    offset: &mut u16,
) {
    let modal = centered_rect(92, 90, area);
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" DSH · 只读 · 未探测运行状态 ")
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    let focus = Style::default()
        .fg(Color::LightCyan)
        .add_modifier(Modifier::BOLD);
    let mut lines = vec![
        Line::styled(s.title.clone(), focus),
        Line::from(format!("会话 ID  {}", s.session_id)),
        Line::from(format!(
            "工作目录  {}",
            if s.cwd.is_empty() {
                "未记录".to_owned()
            } else {
                display_cwd(&s.cwd)
            }
        )),
    ];
    if let Some(m) = s.dsh.as_deref() {
        lines.push(Line::from(format!(
            "创建时间  {}",
            m.created.with_timezone(&Local).format("%Y-%m-%d %H:%M")
        )));
        if m.has_mtime {
            lines.push(Line::from(format!(
                "日志修改  {}",
                s.updated.with_timezone(&Local).format("%Y-%m-%d %H:%M")
            )));
        } else {
            lines.push(Line::from("日志修改时间缺失，按创建时间排序"));
        }
    }
    for message in preview {
        lines.push(Line::styled(message.role.clone(), focus));
        lines.push(Line::from(message.text.clone()));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(
        "用完整 ID 在 DSH 侧栏搜索。找不到时检查工作区及归档筛选。",
    ));
    if let Some(m) = s.dsh.as_deref() {
        lines.push(Line::from(format!(
            "{} · v4 · 历史版本 {} 份 · 目录占用 {}",
            if m.cached_title {
                "缓存标题"
            } else {
                "标题缺失，显示 ID 尾号"
            },
            m.history,
            human_size(s.size_bytes)
        )));
    }
    if let Some(path) = &s.path {
        lines.push(Line::from(format!(
            "日志  {}",
            sanitize_single_line(&path.to_string_lossy())
        )));
    }
    let rows: usize = lines
        .iter()
        .map(|l| wrapped_visual_rows(l, chunks[0].width as usize))
        .sum();
    *offset = (*offset).min(
        rows.saturating_sub(chunks[0].height as usize)
            .min(u16::MAX as usize) as u16,
    );
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((*offset, 0)),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new("c 复制 ID  ↑↓ 滚动  Esc 返回").style(focus),
        chunks[1],
    );
}

#[cfg(target_os = "macos")]
pub(super) fn copy_local(id: &str) -> bool {
    use std::io::Write;
    use std::process::Stdio;
    use std::time::Instant;
    if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "MOSH_CONNECTION"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
        || !is_safe_session_id(id)
        || id.len() > 255
    {
        return false;
    }
    let Ok(mut child) = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let start = Instant::now();
    if child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(id.as_bytes()).is_ok())
    {
        while start.elapsed() < Duration::from_secs(2) {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(not(target_os = "macos"))]
pub(super) fn copy_local(_: &str) -> bool {
    false
}
