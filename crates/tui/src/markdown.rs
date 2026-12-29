use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

// Calm, high-contrast terminal palette inspired by agy CLI.
const FG_PRIMARY: Color = Color::Rgb(220, 226, 244);
const FG_MUTED: Color = Color::Rgb(118, 127, 158);
const FG_SUBTLE: Color = Color::Rgb(78, 86, 114);
const ACCENT_CYAN: Color = Color::Rgb(125, 207, 255);
const ACCENT_BLUE: Color = Color::Rgb(122, 162, 247);
const ACCENT_GREEN: Color = Color::Rgb(158, 206, 106);
const INLINE_CODE_BG: Color = Color::Rgb(38, 42, 61);
const CODE_BLOCK_BG: Color = Color::Rgb(26, 28, 40);

/// Renders a Markdown string into clean, borderless `ratatui` lines styled like `agy` CLI.
pub fn render_markdown(input: &str) -> Vec<Line<'static>> {
    render_markdown_with_width(input, 0)
}

/// Renders Markdown wrapped to `max_width` terminal columns (when `max_width > 0`),
/// preserving the 2-space base indent (and list marker hanging indent) on wrapped lines.
pub fn render_markdown_with_width(input: &str, max_width: usize) -> Vec<Line<'static>> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(input, opts);
    let mut renderer = MdRenderer::new(max_width);
    for event in parser {
        renderer.handle_event(event);
    }
    renderer.finish()
}

struct MdRenderer {
    max_width: usize,
    lines: Vec<Line<'static>>,
    current_spans: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    list_stack: Vec<Option<u64>>,
    blockquote_depth: usize,
    in_code_block: bool,
    code_buffer: String,
    code_lang: String,
    link_url: Option<String>,
    link_text_buf: String,
    // Table buffering
    in_table: bool,
    in_table_head: bool,
    table_headers: Vec<String>,
    table_rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_cell: String,
}

const BASE_INDENT: &str = "  ";

impl MdRenderer {
    fn new(max_width: usize) -> Self {
        Self {
            max_width,
            lines: Vec::new(),
            current_spans: Vec::new(),
            style_stack: vec![Style::default().fg(FG_PRIMARY)],
            list_stack: Vec::new(),
            blockquote_depth: 0,
            in_code_block: false,
            code_buffer: String::new(),
            code_lang: String::new(),
            link_url: None,
            link_text_buf: String::new(),
            in_table: false,
            in_table_head: false,
            table_headers: Vec::new(),
            table_rows: Vec::new(),
            current_row: Vec::new(),
            current_cell: String::new(),
        }
    }

    fn current_style(&self) -> Style {
        let mut style = Style::default();
        for s in &self.style_stack {
            style = style.patch(*s);
        }
        style
    }

    fn push_line(&mut self, line: Line<'static>) {
        self.lines.push(line);
    }

    fn flush_current_line(&mut self) {
        if self.current_spans.is_empty() {
            return;
        }
        let spans = std::mem::take(&mut self.current_spans);
        if self.max_width > 0 {
            let cont_prefix = self.continuation_prefix_spans(&spans);
            for line in wrap_styled_spans(spans, cont_prefix, self.max_width) {
                self.push_line(line);
            }
        } else {
            self.push_line(Line::from(spans));
        }
    }

    fn continuation_prefix_spans(&self, spans: &[Span<'static>]) -> Vec<Span<'static>> {
        if self.blockquote_depth > 0 {
            return self.prefix_spans();
        }
        // Detect list item marker prefix (e.g. "  • ", "    • ", "  1. ") so wrapped
        // continuation lines align cleanly under the item text.
        if spans.len() >= 2
            && spans[0].content.as_ref() == BASE_INDENT
            && spans[1]
                .content
                .trim_start()
                .starts_with("• ")
        {
            let width = BASE_INDENT.chars().count() + spans[1].content.chars().count();
            return vec![Span::raw(" ".repeat(width))];
        }
        if spans.len() >= 2
            && spans[0].content.as_ref() == BASE_INDENT
            && let Some((num_part, _)) = spans[1].content.trim_start().split_once(". ")
            && !num_part.is_empty()
            && num_part.bytes().all(|b| b.is_ascii_digit())
        {
            let width = BASE_INDENT.chars().count() + spans[1].content.chars().count();
            return vec![Span::raw(" ".repeat(width))];
        }
        vec![Span::raw(BASE_INDENT)]
    }

    fn push_blank_line_if_needed(&mut self) {
        if let Some(last) = self.lines.last()
            && !last.spans.is_empty()
        {
            self.lines.push(Line::from(""));
        }
    }

    fn prefix_spans(&self) -> Vec<Span<'static>> {
        let mut spans = vec![Span::raw(BASE_INDENT)];
        for _ in 0..self.blockquote_depth {
            spans.push(Span::styled("│ ", Style::default().fg(FG_SUBTLE)));
        }
        spans
    }

    fn ensure_line_prefix(&mut self) {
        if self.current_spans.is_empty() {
            self.current_spans.extend(self.prefix_spans());
        }
    }

    fn handle_event(&mut self, event: Event<'_>) {
        if self.in_table {
            self.handle_table_event(event);
            return;
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    self.ensure_line_prefix();
                }
                Tag::Heading { level, .. } => {
                    self.flush_current_line();
                    self.push_blank_line_if_needed();
                    self.ensure_line_prefix();
                    let style = match level {
                        HeadingLevel::H1 => Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        HeadingLevel::H2 => Style::default()
                            .fg(ACCENT_CYAN)
                            .add_modifier(Modifier::BOLD),
                        _ => Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    };
                    self.style_stack.push(style);
                }
                Tag::BlockQuote(_) => {
                    self.flush_current_line();
                    self.blockquote_depth += 1;
                    self.style_stack.push(
                        Style::default()
                            .fg(FG_MUTED)
                            .add_modifier(Modifier::ITALIC),
                    );
                }
                Tag::CodeBlock(kind) => {
                    self.flush_current_line();
                    self.in_code_block = true;
                    self.code_buffer.clear();
                    self.code_lang = match kind {
                        CodeBlockKind::Fenced(lang) => lang.trim().to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                }
                Tag::List(start) => {
                    self.flush_current_line();
                    if self.list_stack.is_empty() {
                        self.push_blank_line_if_needed();
                    }
                    self.list_stack.push(start);
                }
                Tag::Item => {
                    self.flush_current_line();
                    let depth = self.list_stack.len().saturating_sub(1);
                    let indent = "  ".repeat(depth);
                    let mut spans = self.prefix_spans();
                    let marker = match self.list_stack.last_mut() {
                        Some(Some(num)) => {
                            let cur = *num;
                            *num += 1;
                            format!("{indent}{cur}. ")
                        }
                        _ => format!("{indent}• "),
                    };
                    spans.push(Span::styled(marker, Style::default().fg(FG_MUTED)));
                    self.current_spans.extend(spans);
                }
                Tag::Emphasis => {
                    self.style_stack
                        .push(Style::default().add_modifier(Modifier::ITALIC));
                }
                Tag::Strong => {
                    self.style_stack.push(
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    );
                }
                Tag::Strikethrough => {
                    self.style_stack.push(
                        Style::default()
                            .fg(FG_MUTED)
                            .add_modifier(Modifier::CROSSED_OUT),
                    );
                }
                Tag::Link { dest_url, .. } => {
                    self.link_url = Some(dest_url.to_string());
                    self.link_text_buf.clear();
                    self.style_stack.push(
                        Style::default()
                            .fg(ACCENT_BLUE)
                            .add_modifier(Modifier::UNDERLINED),
                    );
                }
                Tag::Table(_) => {
                    self.flush_current_line();
                    self.in_table = true;
                    self.table_headers.clear();
                    self.table_rows.clear();
                    self.current_row.clear();
                    self.current_cell.clear();
                }
                _ => {}
            },

            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    self.flush_current_line();
                    if self.list_stack.is_empty() {
                        self.push_blank_line_if_needed();
                    }
                }
                TagEnd::Heading(_) => {
                    self.style_stack.pop();
                    self.flush_current_line();
                    self.push_blank_line_if_needed();
                }
                TagEnd::BlockQuote(_) => {
                    self.flush_current_line();
                    self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                    self.style_stack.pop();
                    self.push_blank_line_if_needed();
                }
                TagEnd::CodeBlock => {
                    self.in_code_block = false;
                    self.emit_code_block();
                    self.push_blank_line_if_needed();
                }
                TagEnd::List(_) => {
                    self.flush_current_line();
                    self.list_stack.pop();
                    if self.list_stack.is_empty() {
                        self.push_blank_line_if_needed();
                    }
                }
                TagEnd::Item => {
                    self.flush_current_line();
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    self.style_stack.pop();
                }
                TagEnd::Link => {
                    self.style_stack.pop();
                    if let Some(url) = self.link_url.take()
                        && !url.is_empty()
                        && url != self.link_text_buf
                    {
                        self.current_spans.push(Span::styled(
                            format!(" ({url})"),
                            Style::default().fg(FG_MUTED),
                        ));
                    }
                    self.link_text_buf.clear();
                }
                _ => {}
            },

            Event::Text(text) => {
                if self.in_code_block {
                    self.code_buffer.push_str(&text);
                } else {
                    if self.link_url.is_some() {
                        self.link_text_buf.push_str(&text);
                    }
                    self.ensure_line_prefix();
                    let style = self.current_style();
                    self.current_spans.push(Span::styled(text.to_string(), style));
                }
            }

            Event::Code(code) => {
                self.ensure_line_prefix();
                self.current_spans.push(Span::styled(
                    code.to_string(),
                    Style::default().fg(ACCENT_CYAN).bg(INLINE_CODE_BG),
                ));
            }

            Event::SoftBreak => {
                if self.in_code_block {
                    self.code_buffer.push('\n');
                } else {
                    self.flush_current_line();
                    self.ensure_line_prefix();
                }
            }

            Event::HardBreak => {
                self.flush_current_line();
                self.ensure_line_prefix();
            }

            Event::Rule => {
                self.flush_current_line();
                let rule_w = if self.max_width > 0 {
                    self.max_width
                        .saturating_sub(BASE_INDENT.len())
                        .clamp(4, 40)
                } else {
                    40
                };
                self.push_line(Line::from(Span::styled(
                    format!("{BASE_INDENT}{}", "─".repeat(rule_w)),
                    Style::default().fg(FG_SUBTLE),
                )));
                self.push_blank_line_if_needed();
            }

            Event::TaskListMarker(checked) => {
                let (marker, color) = if checked {
                    ("✓ ", ACCENT_GREEN)
                } else {
                    ("○ ", FG_MUTED)
                };
                self.current_spans
                    .push(Span::styled(marker.to_string(), Style::default().fg(color)));
            }

            Event::Html(html) | Event::InlineHtml(html) => {
                self.ensure_line_prefix();
                self.current_spans
                    .push(Span::styled(html.to_string(), Style::default().fg(FG_MUTED)));
            }

            _ => {}
        }
    }

    fn handle_table_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(Tag::TableHead) => {
                self.in_table_head = true;
                self.current_row.clear();
            }
            Event::End(TagEnd::TableHead) => {
                self.in_table_head = false;
                self.table_headers = std::mem::take(&mut self.current_row);
            }
            Event::Start(Tag::TableRow) => {
                self.current_row.clear();
            }
            Event::End(TagEnd::TableRow) => {
                if !self.in_table_head {
                    self.table_rows.push(std::mem::take(&mut self.current_row));
                }
            }
            Event::Start(Tag::TableCell) => {
                self.current_cell.clear();
            }
            Event::End(TagEnd::TableCell) => {
                self.current_row
                    .push(std::mem::take(&mut self.current_cell).trim().to_string());
            }
            Event::Text(t) | Event::Code(t) => {
                self.current_cell.push_str(&t);
            }
            Event::SoftBreak | Event::HardBreak => {
                self.current_cell.push(' ');
            }
            Event::End(TagEnd::Table) => {
                self.in_table = false;
                self.emit_table();
                self.push_blank_line_if_needed();
            }
            _ => {}
        }
    }

    fn emit_code_block(&mut self) {
        if !self.code_lang.is_empty() {
            let mut h_spans = self.prefix_spans();
            h_spans.push(Span::styled(
                self.code_lang.clone(),
                Style::default().fg(FG_MUTED),
            ));
            self.push_line(Line::from(h_spans));
        }

        let code_buf = std::mem::take(&mut self.code_buffer);
        let raw = code_buf.trim_end_matches('\n');
        for code_line in raw.split('\n') {
            let mut spans = self.prefix_spans();
            spans.push(Span::styled("│ ", Style::default().fg(FG_SUBTLE)));
            spans.push(Span::styled(
                code_line.to_string(),
                Style::default().fg(FG_PRIMARY).bg(CODE_BLOCK_BG),
            ));
            self.push_line(Line::from(spans));
        }
        self.code_lang.clear();
    }

    fn emit_table(&mut self) {
        let col_count = self
            .table_headers
            .len()
            .max(self.table_rows.iter().map(|r| r.len()).max().unwrap_or(0));
        if col_count == 0 {
            return;
        }
        let mut widths = vec![3usize; col_count];
        for (i, h) in self.table_headers.iter().enumerate() {
            widths[i] = widths[i].max(h.chars().count());
        }
        for row in &self.table_rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }

        if !self.table_headers.is_empty() {
            let mut spans = vec![Span::raw("  ")];
            for (i, w) in widths.iter().enumerate() {
                let text = self
                    .table_headers
                    .get(i)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                spans.push(Span::styled(
                    format!("{text:<w$}"),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ));
                if i + 1 < widths.len() {
                    spans.push(Span::styled("  ", Style::default().fg(FG_SUBTLE)));
                }
            }
            self.push_line(Line::from(spans));

            let total_w: usize = widths.iter().sum::<usize>() + widths.len().saturating_sub(1) * 2;
            self.push_line(Line::from(Span::styled(
                format!("  {}", "─".repeat(total_w)),
                Style::default().fg(FG_SUBTLE),
            )));
        }

        let rows = std::mem::take(&mut self.table_rows);
        for row in rows {
            let mut spans = vec![Span::raw("  ")];
            for (i, w) in widths.iter().enumerate() {
                let text = row.get(i).map(|s| s.as_str()).unwrap_or("");
                spans.push(Span::styled(
                    format!("{text:<w$}"),
                    Style::default().fg(FG_PRIMARY),
                ));
                if i + 1 < widths.len() {
                    spans.push(Span::raw("  "));
                }
            }
            self.push_line(Line::from(spans));
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_current_line();
        if self.in_code_block && !self.code_buffer.is_empty() {
            self.emit_code_block();
        }
        while self
            .lines
            .last()
            .is_some_and(|l| l.spans.is_empty() || l.to_string().trim().is_empty())
        {
            self.lines.pop();
        }
        self.lines
    }
}

/// Word-wraps styled spans to `max_width`, placing `continuation_prefix` at the start
/// of every wrapped continuation line so leading indentation is preserved.
fn wrap_styled_spans(
    spans: Vec<Span<'static>>,
    continuation_prefix: Vec<Span<'static>>,
    max_width: usize,
) -> Vec<Line<'static>> {
    if max_width == 0 {
        return vec![Line::from(spans)];
    }

    let mut total_len = 0usize;
    for s in &spans {
        total_len += s.content.chars().count();
    }
    if total_len <= max_width {
        return vec![Line::from(spans)];
    }

    let mut tokens: Vec<(String, Style, bool)> = Vec::new(); // (text, style, is_space)
    for s in spans {
        let style = s.style;
        let mut buf = String::new();
        let mut in_space: Option<bool> = None;
        for ch in s.content.chars() {
            let sp = ch.is_whitespace();
            match in_space {
                Some(prev) if prev == sp => buf.push(ch),
                Some(prev) => {
                    tokens.push((std::mem::take(&mut buf), style, prev));
                    buf.push(ch);
                    in_space = Some(sp);
                }
                None => {
                    buf.push(ch);
                    in_space = Some(sp);
                }
            }
        }
        if !buf.is_empty() {
            tokens.push((buf, style, in_space.unwrap_or(false)));
        }
    }

    let cont_width: usize = continuation_prefix
        .iter()
        .map(|s| s.content.chars().count())
        .sum();

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_len = 0usize;
    let mut prefix_len = 0usize;
    let mut at_line_start = true;
    let mut is_first_line = true;

    for (text, style, is_space) in tokens {
        let tlen = text.chars().count();
        if is_space {
            if is_first_line && at_line_start {
                prefix_len += tlen;
                current.push(Span::styled(text, style));
                current_len += tlen;
                continue;
            }
            if at_line_start {
                continue;
            }
            if current_len + tlen <= max_width {
                current.push(Span::styled(text, style));
                current_len += tlen;
            } else {
                out.push(Line::from(std::mem::take(&mut current)));
                current = continuation_prefix.clone();
                current_len = cont_width;
                is_first_line = false;
                at_line_start = true;
            }
            continue;
        }

        let min_prefix = if is_first_line { prefix_len } else { cont_width };
        if current_len > min_prefix && current_len + tlen > max_width {
            while let Some(last) = current.last() {
                if last.content.chars().all(char::is_whitespace) && current_len > min_prefix {
                    current_len -= last.content.chars().count();
                    current.pop();
                } else {
                    break;
                }
            }
            out.push(Line::from(std::mem::take(&mut current)));
            current = continuation_prefix.clone();
            current_len = cont_width;
            is_first_line = false;
        }

        let avail = max_width
            .saturating_sub(if is_first_line { prefix_len } else { cont_width })
            .max(1);
        if tlen <= avail || current_len + tlen <= max_width {
            current.push(Span::styled(text, style));
            current_len += tlen;
            at_line_start = false;
        } else {
            let mut chunk = String::new();
            let mut clen = 0usize;
            for ch in text.chars() {
                if current_len + clen >= max_width && current_len + clen > min_prefix {
                    if !chunk.is_empty() {
                        current.push(Span::styled(std::mem::take(&mut chunk), style));
                        clen = 0;
                    }
                    out.push(Line::from(std::mem::take(&mut current)));
                    current = continuation_prefix.clone();
                    current_len = cont_width;
                    is_first_line = false;
                }
                chunk.push(ch);
                clen += 1;
            }
            if !chunk.is_empty() {
                current_len += clen;
                current.push(Span::styled(chunk, style));
            }
            at_line_start = false;
        }
    }

    if !current.is_empty() {
        out.push(Line::from(current));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_inline_styles_and_code_blocks() {
        let md = "# Title\n\nHello **bold** and `code`.\n\n```rust\nfn main() {}\n```\n";
        let lines = render_markdown(md);
        let rendered: Vec<String> = lines.iter().map(|l| l.to_string()).collect();

        assert!(rendered.iter().any(|l| l == "  Title"));
        assert!(rendered.iter().any(|l| l == "  Hello bold and code."));
        assert!(rendered.iter().any(|l| l == "  rust"));
        assert!(rendered.iter().any(|l| l == "  │ fn main() {}"));
    }

    #[test]
    fn renders_lists_quotes_and_tables() {
        let md = "> quoted\n\n- first\n  - nested\n- second\n\n| Col A | Col B |\n| --- | --- |\n| 1 | two |\n";
        let lines = render_markdown(md);
        let rendered: Vec<String> = lines.iter().map(|l| l.to_string()).collect();

        assert!(rendered.iter().any(|l| l == "  │ quoted"));
        assert!(rendered.iter().any(|l| l == "  • first"));
        assert!(rendered.iter().any(|l| l == "    • nested"));
        assert!(rendered.iter().any(|l| l == "  • second"));
        assert!(rendered.iter().any(|l| l.starts_with("  Col A")));
        assert!(rendered.iter().any(|l| l.starts_with("  ───")));
        assert!(rendered.iter().any(|l| l.contains("two")));
    }

    #[test]
    fn handles_unclosed_streaming_code_block_gracefully() {
        let md = "Working on it:\n\n```bash\necho hi";
        let lines = render_markdown(md);
        let rendered: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert!(rendered.iter().any(|l| l.contains("bash")));
        assert!(rendered.iter().any(|l| l.contains("echo hi")));
    }
}
